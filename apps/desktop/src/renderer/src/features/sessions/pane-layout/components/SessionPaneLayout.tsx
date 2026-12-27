// The session view's pane layout: the conversation and, beside it, the block of panes — the row
// of main panes in the person's order and the terminal above or below it — with the one place
// each pane body is mounted from the pane registry by kind. Layout lives in `PaneLayoutStore`;
// this component subscribes and dispatches.
//
// A pane's header drags it along the row on the shared pointer reorder, or past the middle of the
// conversation to move the whole block to its other side; the terminal's header drags it above or
// below the row. The block scrolls sideways when the row does not fit beside the conversation's
// floor, and a pane just opened is scrolled into view. The window's chords move the focused pane
// (`contributions/commands.ts`); the block's own keys focus and close panes.

import "./SessionPaneLayout.css";

import { ScreenBack } from "#renderer/components/ScreenBack/ScreenBack.js";
import { FoldedControlsContext, usePaneLevel } from "../hooks/usePaneLevel.js";
import { CoarsePointerContext } from "#renderer/components/OwnerWindow/context.js";
import type { MoveChoice } from "#renderer/lib/reorder-drag.js";
import {
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { isElement, isHTMLElement } from "@floating-ui/utils/dom";

import { PaneEdgeDragContext } from "#renderer/components/PaneEdge/drag-context.js";
import { usePaneEdgeDrag } from "#renderer/components/PaneEdge/hooks/usePaneEdgeDrag.js";
import type { ElementResizeWatch } from "#renderer/lib/element-resize.js";
import { type PaneEdgeProps } from "#renderer/components/PaneEdge/PaneEdge.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { revealInRow } from "#renderer/lib/scroll/chokepoint.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { parsePaneAddress } from "#renderer/routing/panes/parse-address.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { useReorderDrag, type ReorderDragSettings } from "#renderer/hooks/useReorderDrag.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { type PaneContext } from "#renderer/registries/panes/context.js";
import { type PaneRegistry } from "#renderer/registries/panes/registry.js";
import { useBrowserBack } from "#renderer/hooks/useBrowserBack.js";
import { useViewDismissal } from "#renderer/hooks/useViewDismissal.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import {
  CONVERSATION_FLOOR_REM,
  PANE_ROW_HEIGHT_FLOOR_REM,
  TERMINAL_PANE_HEIGHT_FLOOR_REM,
} from "#renderer/styles/palette.js";
import { usePaneLayoutState } from "../hooks/usePaneLayoutState.js";
import { useKeptPaneSizes } from "../hooks/useKeptPaneSizes.js";
import { type PaneLayoutStore } from "../store.js";
import type { SessionPaneControls } from "../../header/panes.js";
import { closesPane, paneLayoutActsOn } from "../acts.js";
import { useMountedPaneLayout } from "../hooks/useMountedPaneLayout.js";
import { rowPanes, terminalPane, type SessionPane } from "../state.js";
import { commitPaneDrop } from "../drag.js";
import { PANE_WIDTH_RULE_BY_KIND } from "../widths.js";
import { useReadInspectedCheckout } from "../hooks/useReadInspectedCheckout.js";
import type { SessionInspector } from "../hooks/usePaneOpenRequests.js";
import { SessionPaneSlot, paneSlotSelector, type PaneSlotPlacement } from "./SessionPaneSlot.js";

/** What the pane layout needs: its store, its registry, each pane's context, the conversation. */
export interface SessionPaneLayoutProps {
  readonly layout: PaneLayoutStore;
  readonly sessionTitle?: string | undefined;
  readonly controls?: SessionPaneControls | undefined;
  readonly inspector?: SessionInspector | undefined;
  /** A palette command can resolve while the closing dialog still holds focus. */
  readonly isModalDialogOpen?: boolean;
  /** Where pane bodies come from. Passed rather than reached for, so a host picks its own. */
  readonly registry: PaneRegistry;
  /** What each pane's body is handed, or why its address cannot be served. */
  readonly paneContextFor: (pane: SessionPane) => PaneContext | Refusal;
  /** Whether the session's store has opened; until it has, each pane draws its frame alone. */
  readonly isSessionOpen: boolean;
  /** The session whose workspace the inspector opens. */
  readonly sessionId: string | undefined;
  /** The conversation the block stands beside: its header, transcript and composer. */
  readonly conversation: React.ReactNode;
  /** The durable store the pane sizes a person set are kept in, for this install. */
  readonly uiStateStore: UiStateStore;
  /** Told each refusal of the kept sizes: a read that failed, or a write the store refused. */
  readonly onPaneSizesRefused: (refusal: Refusal) => void;
}

/** The conversation and the block of panes beside it, arranged by a `PaneLayoutStore`. */
export function SessionPaneLayout(props: SessionPaneLayoutProps): React.JSX.Element {
  const { layout } = props;
  const state = usePaneLayoutState(layout);
  const {
    paneWindows,
    isFocused,
    isCommandTarget,
    isFrameFolded,
    setPaneFloor: setFloor,
  } = useSessionViews();
  const level = usePaneLevel(layout, state, isFrameFolded, props.controls);
  const reveal = level.reveal;
  const fullWidth = isFrameFolded ? level.shown : state.fullWidthPaneId;
  const detach = useCallback(
    (pane: SessionPane) => {
      const address = parsePaneAddress(pane.kind, pane.entity);
      if ("code" in address || address.kind === "transcript") return;
      if (paneWindows?.detach(address)) layout.close(pane.paneId);
    },
    [layout, paneWindows],
  );
  useEffect(() => {
    if (!isFocused || !paneWindows) return undefined;
    return paneWindows.registerDetach(() => {
      const { panes, focusedPaneId } = layout.snapshot();
      const pane = panes.find((each) => each.paneId === focusedPaneId);
      if (pane) detach(pane);
    });
  }, [layout, isFocused, paneWindows, detach]);
  useLayoutEffect(() => {
    setFloor?.(
      Math.max(0, ...state.panes.map((pane) => PANE_WIDTH_RULE_BY_KIND[pane.kind].floorRem)),
    );
    return () => setFloor?.(0);
  }, [state.panes, setFloor]);
  const layoutRef = useRef<HTMLDivElement>(null);
  const conversationRef = useRef<HTMLDivElement>(null);
  const blockRef = useRef<HTMLDivElement>(null);
  const drawBlockScrollbar = useDrawOverlayScrollbar(blockRef);
  const [isOverConversation, setIsOverConversation] = useState(false);
  const edgeDrag = usePaneEdgeDrag();
  // The pane holding the window's focus, so a pane closed under focus hands it on.
  const focusHolderPaneIdRef = useRef<string | undefined>(undefined);

  // Read here, in the component with the context: outside `LiveAnnouncerProvider` this throws
  // instead of moving panes in a silence nobody can detect.
  const announce = useAnnounce();
  const clock = useClock();
  const row = useMemo(() => rowPanes(state.panes), [state.panes]);
  const terminal = terminalPane(state.panes);
  const isFull = fullWidth !== undefined;
  const sizes = useKeptPaneSizes(props.uiStateStore);
  const { onPaneSizesRefused } = props;
  useEffect(() => {
    if (sizes.lastRefusal !== undefined) {
      onPaneSizesRefused(sizes.lastRefusal);
    }
  }, [sizes.lastRefusal, onPaneSizesRefused]);

  // Focusing a pane moves DOM focus into its frame, and the slot's `focusin` moves the layout's
  // focus with it; the pane is brought into view along the row by the chokepoint, never by the
  // focus itself. A pane hidden behind another's full width takes no DOM focus, so the layout is
  // moved to it directly too.
  const focusPaneFrame = useCallback(
    (paneId: string) => {
      const block = blockRef.current;
      const slot = block?.querySelector<HTMLElement>(paneSlotSelector(paneId));
      if (block !== null && slot !== null && slot !== undefined) {
        slot.querySelector<HTMLElement>(".meridian-pane")?.focus({ preventScroll: true });
        revealInRow(block, slot, "pane-reveal");
      }
      reveal(paneId);
    },
    [reveal],
  );

  const readInspectedCheckout = useReadInspectedCheckout(props.sessionId);
  // Built once per (layout, announcer, session) and shared by this component's keys, the window's
  // chords and the palette rows in `contributions/commands.ts`, so a chord and a row cannot mean
  // two moves.
  const acts = useMemo(
    () =>
      paneLayoutActsOn(layout, announce, {
        focusPane: focusPaneFrame,
        readInspectedCheckout,
      }),
    [layout, announce, focusPaneFrame, readInspectedCheckout],
  );
  const { inspector } = props;
  useLayoutEffect(() => inspector?.bind(acts.openInspector), [acts, inspector]);
  useMountedPaneLayout(acts, level.foldedControls ?? props.controls, inspector);

  // A pane holding the full width does not move; the order it sits in stays as it was.
  const rowKeys = useMemo(() => (isFull ? [] : row.map((pane) => pane.paneId)), [isFull, row]);
  const commitRowMove = useCallback(
    (paneId: string, toPosition: number) => {
      commitPaneDrop(layout, paneId, { kind: "row", toPosition }, announce);
    },
    [layout, announce],
  );
  const rowSettings: ReorderDragSettings<string> = {
    onDropInPlace: (paneId) => {
      commitPaneDrop(layout, paneId, { kind: "in-place" }, announce);
    },
    beyond: {
      // Past the middle of the conversation, the block would move to its other side.
      contains: (pointerX) => {
        const box = conversationRef.current?.getBoundingClientRect();
        if (box === undefined) {
          return false;
        }
        const middle = box.left + box.width / 2;
        return state.side === "right" ? pointerX < middle : pointerX > middle;
      },
      onHover: setIsOverConversation,
      onDrop: (paneId) => {
        commitPaneDrop(layout, paneId, { kind: "across-conversation" }, announce);
      },
    },
  };
  const rowDrag = useReorderDrag("horizontal", rowKeys, commitRowMove, clock, rowSettings);
  // The block moved sides under a pane let go past the conversation: glide it from where the hand
  // left it. Nothing is waiting after a chord's move, so the settle is then a no-op.
  useLayoutEffect(() => {
    rowDrag.settle();
  }, [rowDrag, state.side]);

  const isStacked = terminal !== undefined && row.length > 0;
  const terminalKeys = useMemo(() => {
    if (terminal === undefined || !isStacked || isFull) {
      return [];
    }
    return state.terminalPlace === "above"
      ? [terminal.paneId, ROW_KEY]
      : [ROW_KEY, terminal.paneId];
  }, [terminal, isStacked, isFull, state.terminalPlace]);
  const commitTerminalMove = useCallback(
    (paneId: string, toIndex: number) => {
      const place = toIndex === 0 ? "above" : "below";
      commitPaneDrop(layout, paneId, { kind: "terminal", place }, announce);
    },
    [layout, announce],
  );
  const terminalDrag = useReorderDrag("vertical", terminalKeys, commitTerminalMove, clock, {
    isHandleRequired: true,
    onDropInPlace: (paneId) => {
      commitPaneDrop(layout, paneId, { kind: "in-place" }, announce);
    },
  });

  // A pane just opened, or brought forward again, is scrolled into view along the row, and one
  // opened while this view is drawn takes the window's focus: the pane focused before it takes
  // the focus back when it closes. One opened before the view was drawn takes none, so drawing
  // the view never moves the focus.
  const lastOpened = state.lastOpened;
  const drawnSinceSerialRef = useRef(lastOpened?.serial ?? 0);
  const liveOpeners = useRef(new Map<string, HTMLElement>());
  const openedPane = state.panes.find((pane) => pane.paneId === lastOpened?.paneId);
  const waitsForFocusReturn = keepsLiveOpener(openedPane?.kind);
  // Capture the opener synchronously. A mounted heading can take focus as soon
  // as the request is delivered, before the next React commit.
  useLayoutEffect(() => {
    let opened = layout.snapshot().lastOpened;
    return layout.subscribe(({ panes, lastOpened: next }) => {
      if (next === opened) return;
      opened = next;
      if (!next) return;
      const pane = panes.find((candidate) => candidate.paneId === next.paneId);
      if (!pane || !keepsLiveOpener(pane.kind)) return;
      if (pane.restoreFocus) {
        liveOpeners.current.delete(next.paneId);
        return;
      }
      const view = layoutRef.current;
      const active = view?.ownerDocument.activeElement;
      if (!isHTMLElement(active) || !view?.contains(active)) {
        liveOpeners.current.delete(next.paneId);
      } else if (
        !blockRef.current?.querySelector(paneSlotSelector(next.paneId))?.contains(active)
      ) {
        // A command can start in a sibling pane's field just as it can in the draft.
        liveOpeners.current.set(next.paneId, active);
      }
    });
  }, [layout]);
  useLayoutEffect(() => {
    const block = blockRef.current;
    if (lastOpened === undefined || block === null || waitsForFocusReturn) {
      return;
    }
    const slot = block.querySelector(paneSlotSelector(lastOpened.paneId));
    if (!slot) return;
    if (lastOpened.serial > drawnSinceSerialRef.current) {
      drawnSinceSerialRef.current = lastOpened.serial;
      focusPaneFrame(lastOpened.paneId);
      return;
    }
    revealInRow(block, slot, "pane-reveal");
  }, [lastOpened, focusPaneFrame, waitsForFocusReturn]);

  // The palette and the closing list restore focus in or just after their layout effects.
  // Follow them once. A field that has already taken focus in the pane keeps it.
  useEffect(() => {
    const block = blockRef.current;
    if (
      !block ||
      !waitsForFocusReturn ||
      !lastOpened ||
      lastOpened.serial <= drawnSinceSerialRef.current
    )
      return;
    if (!isFocused || !isCommandTarget) {
      drawnSinceSerialRef.current = lastOpened.serial;
      return;
    }
    if (props.isModalDialogOpen) return;
    let current = true;
    queueMicrotask(() => {
      if (!current) return;
      drawnSinceSerialRef.current = lastOpened.serial;
      const latest = layout.snapshot();
      if (latest.lastOpened !== lastOpened || latest.focusedPaneId !== lastOpened.paneId) return;
      const slot = block.querySelector(paneSlotSelector(lastOpened.paneId));
      if (!slot) return;
      const active = block.ownerDocument.activeElement;
      if (slot.contains(active)) {
        revealInRow(block, slot, "pane-reveal");
        return;
      }
      if (
        !openedPane?.restoreFocus &&
        isHTMLElement(active) &&
        layoutRef.current?.contains(active)
      ) {
        liveOpeners.current.set(lastOpened.paneId, active);
      }
      focusPaneFrame(lastOpened.paneId);
    });
    return () => {
      current = false;
    };
  }, [
    layout,
    lastOpened,
    focusPaneFrame,
    isFocused,
    isCommandTarget,
    openedPane,
    waitsForFocusReturn,
    props.isModalDialogOpen,
  ]);

  // Only after the close commits is the opener visible again under a full-width pane.
  const focusedPaneId = state.focusedPaneId;
  const mountedLayout = useRef(state);
  useLayoutEffect(() => {
    const before = mountedLayout.current;
    mountedLayout.current = state;
    if (before.panes === state.panes) return;
    const holder = focusHolderPaneIdRef.current;
    const opener = holder && liveOpeners.current.get(holder);
    for (const id of liveOpeners.current.keys()) {
      if (!state.panes.some((pane) => pane.paneId === id)) liveOpeners.current.delete(id);
    }
    if (!holder || state.panes.some((pane) => pane.paneId === holder)) return;
    focusHolderPaneIdRef.current = undefined;
    const owner = layoutRef.current?.ownerDocument;
    if (
      !owner ||
      !isFocused ||
      !isCommandTarget ||
      // Focus the person already moved elsewhere stays where they put it.
      (owner.activeElement && owner.activeElement !== owner.body)
    ) {
      return;
    }
    // A divider can have selected a neighbor without moving the old pane's caret.
    if (before.focusedPaneId === holder) {
      const closed = before.panes.find((pane) => pane.paneId === holder);
      if (closed?.restoreFocus) closed.restoreFocus();
      else if (opener && layoutRef.current?.contains(opener)) {
        opener.focus({ preventScroll: true });
        const source = opener.closest(paneSlotSelector());
        const block = blockRef.current;
        if (source && block?.contains(source) && owner.activeElement === opener)
          revealInRow(block, source, "pane-reveal");
      }
    }
    if (focusedPaneId !== undefined && (!owner.activeElement || owner.activeElement === owner.body))
      focusPaneFrame(focusedPaneId);
  }, [state, isFocused, isCommandTarget, focusedPaneId, focusPaneFrame]);

  // Back restores focus after the conversation is no longer inert. Resizing a
  // split never moves focus out of a menu or a field that stayed visible.
  const previousLevel = useRef(level.shown);
  useLayoutEffect(() => {
    const before = previousLevel.current;
    previousLevel.current = level.shown;
    const view = layoutRef.current;
    if (
      before === level.shown ||
      !isFrameFolded ||
      !isFocused ||
      !isCommandTarget ||
      !view ||
      props.isModalDialogOpen
    )
      return;
    const owner = view.ownerDocument;
    const active = owner.activeElement;
    if (active && active !== owner.body && !active.closest("[inert]")) return;
    if (level.shown) {
      focusPaneFrame(level.shown);
      return;
    }
    const pane = state.panes.find((each) => each.paneId === before);
    const opener = before && liveOpeners.current.get(before);
    if (pane?.restoreFocus) pane.restoreFocus();
    else if (opener && conversationRef.current?.contains(opener))
      opener.focus({ preventScroll: true });
    if (owner.activeElement === owner.body) conversationRef.current?.focus({ preventScroll: true });
  }, [
    level.shown,
    isFrameFolded,
    isFocused,
    isCommandTarget,
    props.isModalDialogOpen,
    state.panes,
    focusPaneFrame,
  ]);

  const onBlockFocus = useCallback((event: React.FocusEvent<HTMLDivElement>) => {
    focusHolderPaneIdRef.current =
      event.target.closest<HTMLElement>(paneSlotSelector())?.dataset["paneId"];
  }, []);
  const onBlockBlur = useCallback(
    (event: React.FocusEvent<HTMLDivElement>) => {
      // Focus that left for somewhere else is no longer a pane's to hand on.
      if (event.relatedTarget !== null && !event.currentTarget.contains(event.relatedTarget)) {
        focusHolderPaneIdRef.current = undefined;
        inspector?.leave();
      }
    },
    [inspector],
  );

  useBrowserBack(
    "pane",
    !isFrameFolded && isCommandTarget && state.panes.length > 0
      ? () => {
          const id = focusedPaneId ?? state.panes.at(-1)?.paneId;
          if (!id) return undefined;
          return () => {
            layout.focus(id);
            acts.closeFocusedPane();
          };
        }
      : undefined,
  );
  const leaveFullWidth = useViewDismissal("fullWidth", (event) => {
    if (fullWidth === undefined) return undefined;
    // Ordinary pane fields keep Escape. Preview yields it after discarding typed text, and a
    // child's conversation goes back into the row before Interrupt.
    if (
      isElement(event.target) &&
      blockRef.current?.contains(event.target) &&
      isEditableTarget(event.target) &&
      !event.target.hasAttribute("data-dismiss-full-width")
    )
      return undefined;
    return isFrameFolded ? level.back : () => layout.setFullWidth(undefined);
  });
  const onKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLDivElement>) => {
      leaveFullWidth?.(event);
      if (event.isPropagationStopped() || event.nativeEvent.isComposing) return;
      if (event.key === "Escape" && !isFull && isElement(event.target)) {
        // Dragging a divider can change the layout's focus without moving the DOM caret.
        const id = event.target.closest<HTMLElement>(paneSlotSelector())?.dataset["paneId"];
        const pane = state.panes.find((entry) => entry.paneId === id);
        if (pane && closesPane(event, pane.kind)) {
          layout.focus(pane.paneId);
          acts.closeFocusedPane();
          event.preventDefault();
          return;
        }
      }
      // `Alt` alone, so nothing collides with the palette's `$mod` chords or the window's
      // `Alt+Shift` moves.
      if (!event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) {
        return;
      }
      // Not from inside a widget that owns these keys: on macOS Option+Arrow moves the caret
      // by word and Option+Backspace deletes a word, and a find field, composer or listbox
      // bubbles those here. The chords stay available from the pane chrome.
      if (isEditableTarget(event.target)) {
        return;
      }
      switch (event.key) {
        case "ArrowRight":
          acts.focusNextPane();
          event.preventDefault();
          return;
        case "ArrowLeft":
          acts.focusPreviousPane();
          event.preventDefault();
          return;
        case "Backspace":
        case "Delete":
          // Consumed only where there is a pane to close, so an unfocused layout leaves
          // Backspace to whatever else wanted it, as the window's binding table does.
          if (focusedPaneId !== undefined) {
            acts.closeFocusedPane();
            event.preventDefault();
          }
          return;
        default:
          return;
      }
    },
    [acts, layout, leaveFullWidth, isFull, focusedPaneId, state.panes],
  );

  const focusPane = useCallback(
    (paneId: string) => {
      layout.focus(paneId);
    },
    [layout],
  );
  const closePane = useCallback(
    (paneId: string) => {
      layout.close(paneId);
    },
    [layout],
  );
  const toggleFullWidth = useCallback(
    (paneId: string) => {
      layout.setFullWidth(layout.snapshot().fullWidthPaneId === paneId ? undefined : paneId);
    },
    [layout],
  );
  // Every limit is root-relative, so each measure is a new function at a new text size and the
  // edges read their limits again.
  const rootPx = useRootFontSizePx();
  // A pane may be dragged as wide as leaves the conversation its floor.
  const measureWidthCeilingPx = useCallback(
    (watch?: ElementResizeWatch): number => {
      const element = layoutRef.current;
      if (element === null) {
        return 0;
      }
      watch?.observe(element);
      return element.getBoundingClientRect().width - CONVERSATION_FLOOR_REM * rootPx;
    },
    [rootPx],
  );
  const { terminalHeightPx, setPaneWidth, setTerminalHeight } = sizes;
  // The last edge moved gets its requested share first. Its neighbors still shrink
  // to their floors and the row can scroll past them.
  const [lastSized, setLastSized] = useState<SessionPane["kind"]>();
  const keepWidth = useCallback<typeof setPaneWidth>(
    (kind, width) => {
      setLastSized(width === undefined ? undefined : kind);
      setPaneWidth(kind, width);
    },
    [setPaneWidth],
  );
  // The terminal and the row each keep the height they stop being readable under.
  const measureTerminalHeight = useCallback<PaneEdgeProps["measureLimits"]>(
    (stacked) => {
      const height = stacked.parentElement?.getBoundingClientRect().height ?? 0;
      return {
        minimumPx: TERMINAL_PANE_HEIGHT_FLOOR_REM * rootPx,
        maximumPx: height - PANE_ROW_HEIGHT_FLOOR_REM * rootPx,
      };
    },
    [rootPx],
  );
  const previewTerminalHeight = useCallback((heightPx: number | undefined) => {
    if (heightPx === undefined) {
      blockRef.current?.style.removeProperty(LIVE_TERMINAL_HEIGHT_PROPERTY);
    } else {
      blockRef.current?.style.setProperty(LIVE_TERMINAL_HEIGHT_PROPERTY, `${String(heightPx)}px`);
    }
  }, []);

  const coarse = useContext(CoarsePointerContext);
  const moves = useMemo(() => {
    if (!coarse || isFull || isFrameFolded) return undefined;
    const options = new Map<string, readonly MoveChoice[]>();
    for (const [index, id] of rowKeys.entries()) {
      options.set(id, [
        { label: "Move left", move: index > 0 ? () => commitRowMove(id, index - 1) : undefined },
        {
          label: "Move right",
          move: index + 1 < rowKeys.length ? () => commitRowMove(id, index + 1) : undefined,
        },
        {
          label: "Move across conversation",
          move: () => commitPaneDrop(layout, id, { kind: "across-conversation" }, announce),
        },
      ]);
    }
    if (terminal && isStacked) {
      const up = state.terminalPlace === "below";
      options.set(terminal.paneId, [
        {
          label: up ? "Move up" : "Move down",
          move: () => commitTerminalMove(terminal.paneId, up ? 0 : 1),
        },
      ]);
    }
    return options;
  }, [
    coarse,
    isFull,
    isFrameFolded,
    rowKeys,
    commitRowMove,
    layout,
    announce,
    terminal,
    isStacked,
    state.terminalPlace,
    commitTerminalMove,
  ]);

  const slotFor = (pane: SessionPane, placement: PaneSlotPlacement): React.JSX.Element => {
    const drag = placement === "row" ? rowDrag : terminalDrag;
    return (
      <SessionPaneSlot
        key={pane.paneId}
        pane={pane}
        isFocused={isFrameFolded ? level.shown === pane.paneId : focusedPaneId === pane.paneId}
        isFolded={isFrameFolded}
        isHidden={isFrameFolded && level.shown !== pane.paneId}
        placement={placement}
        side={state.side}
        terminalPlace={state.terminalPlace}
        widthPx={sizes.widthsPx[pane.kind]}
        isFullWidth={fullWidth === pane.paneId}
        registry={props.registry}
        paneContextFor={props.paneContextFor}
        isSessionOpen={props.isSessionOpen}
        moves={moves?.get(pane.paneId)}
        registerItem={drag.itemRef(pane.paneId)}
        registerDragHandle={isFrameFolded ? undefined : drag.handleRef(pane.paneId)}
        measureWidthCeilingPx={measureWidthCeilingPx}
        measureTerminalHeight={measureTerminalHeight}
        previewTerminalHeight={previewTerminalHeight}
        fileColumnWidthPx={pane.kind === "diff" ? sizes.fileColumnWidthPx : undefined}
        onSetFileColumnWidth={sizes.setFileColumnWidth}
        isLastSized={pane.kind === lastSized && sizes.widthsPx[pane.kind] !== undefined}
        onSetWidth={keepWidth}
        onSetTerminalHeight={setTerminalHeight}
        onFocus={focusPane}
        onClose={closePane}
        onDetach={paneWindows && props.isSessionOpen && !pane.openRefusal ? detach : undefined}
        onToggleFullWidth={toggleFullWidth}
      />
    );
  };

  // The narrowest the block's content gets: every row pane at its floor, or the terminal alone.
  const floorPanes = row.length > 0 ? row : state.panes;
  const blockStyle: PaneBlockStyle = {
    "--meridian-pane-row-floor": `${String(
      floorPanes.reduce((sum, pane) => sum + PANE_WIDTH_RULE_BY_KIND[pane.kind].floorRem, 0),
    )}rem`,
    ...(terminalHeightPx === undefined
      ? {}
      : { "--meridian-terminal-pane-height": `${String(terminalHeightPx)}px` }),
  };
  return (
    <div
      ref={layoutRef}
      className="meridian-pane-layout"
      data-side={state.side}
      data-full-width={isFull ? "" : undefined}
      data-folded={isFrameFolded || undefined}
      data-pane-level={level.shown && isFocused ? "" : undefined}
      data-resizing={edgeDrag.isResizing ? "" : undefined}
    >
      <PaneEdgeDragContext value={edgeDrag}>
        {level.shown && (
          <div className="meridian-pane-layout__back">
            <ScreenBack
              label={props.sessionTitle ?? "Session"}
              accessibleName={`Back to ${props.sessionTitle ?? "session"}`}
              onBack={level.back}
            />
          </div>
        )}
        <div
          ref={conversationRef}
          className="meridian-pane-layout__conversation"
          tabIndex={-1}
          inert={isFull}
        >
          <FoldedControlsContext value={level.foldedControls}>
            {props.conversation}
          </FoldedControlsContext>
        </div>
        {state.panes.length === 0 ? null : (
          <div
            ref={drawBlockScrollbar}
            inert={isFrameFolded && !level.shown}
            className="meridian-pane-layout__block"
            data-terminal={terminal === undefined ? undefined : isStacked ? "stacked" : "alone"}
            data-terminal-place={state.terminalPlace}
            style={blockStyle}
            role="group"
            aria-label="Open panes"
            onKeyDown={onKeyDown}
            onFocus={onBlockFocus}
            onBlur={onBlockBlur}
          >
            {row.length === 0 ? null : (
              <div className="meridian-pane-layout__row" ref={terminalDrag.itemRef(ROW_KEY)}>
                {row.map((pane) => slotFor(pane, "row"))}
              </div>
            )}
            {terminal === undefined
              ? null
              : slotFor(terminal, isStacked ? "terminal-stacked" : "terminal-alone")}
          </div>
        )}
      </PaneEdgeDragContext>
      {isOverConversation ? (
        <div className="meridian-pane-layout__side-mark" aria-hidden="true" />
      ) : null}
    </div>
  );
}

/** The terminal drag's key for the row of main panes, which moves with it but is not dragged. */
const ROW_KEY = "$row";

/** The property a dragged divider draws the terminal's height on, ahead of the height it keeps. */
const LIVE_TERMINAL_HEIGHT_PROPERTY = "--meridian-terminal-pane-height-live";

/** Carries the row's floor and the terminal height a person set into the block's sheet. */
interface PaneBlockStyle extends React.CSSProperties {
  readonly "--meridian-pane-row-floor": string;
  readonly "--meridian-terminal-pane-height"?: string;
}

function keepsLiveOpener(kind: SessionPane["kind"] | undefined): boolean {
  return kind === "inspector" || kind === "browser" || kind === "terminal" || kind === "diff";
}
