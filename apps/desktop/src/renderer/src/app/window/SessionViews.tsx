import "./SessionViews.css";
import { isHTMLElement } from "@floating-ui/utils/dom";
import { useId, useCallback, useContext, useLayoutEffect, useRef, useState } from "react";

import { CoarsePointerContext } from "#renderer/components/OwnerWindow/context.js";
import type { MoveChoice } from "#renderer/lib/reorder-drag.js";
import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import type { BlockPaneAddress } from "#renderer/routing/panes/address.js";
import type { BlockPaneKind } from "#renderer/routing/panes/kinds.js";
import { PaneEdgeDragContext } from "#renderer/components/PaneEdge/drag-context.js";
import { usePaneEdgeDrag } from "#renderer/components/PaneEdge/hooks/usePaneEdgeDrag.js";
import { PaneEdge, type PaneEdgeProps } from "#renderer/components/PaneEdge/PaneEdge.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useReorderDrag } from "#renderer/hooks/useReorderDrag.js";
import { observeElementResize, type ElementResizeWatch } from "#renderer/lib/element-resize.js";
import { revealInRow } from "#renderer/lib/scroll/chokepoint.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { type ScreenContext } from "#renderer/registries/screens/context.js";
import { useBrowserBack } from "#renderer/hooks/useBrowserBack.js";
import { ViewDismissalsContext } from "#renderer/hooks/useViewDismissal.js";
import { useSessionDismissals } from "#renderer/registries/keybindings/hooks/useSessionDismissals.js";
import { useActiveSessionStore } from "#renderer/store/session/hooks/useActiveSessionStore.js";
import { isScreenBehindList } from "#renderer/store/window/store.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import {
  SessionViewsContext,
  useSessionViews,
} from "#renderer/store/window/hooks/useSessionViews.js";
import { type SessionView } from "#renderer/store/window/layout/views.js";
import { paneWindowId } from "#shared/window/frame-name.js";
import { AppRouter } from "../AppRouter.js";
import type { WindowStores } from "./stores.js";
import type { useViewDrag } from "../hooks/useViewDrag.js";

/** An independently sized row of views. Only explicit switches change a view's subject. */
export function SessionViews({
  context,
  windows,
  drag,
}: {
  readonly drag: ReturnType<typeof useViewDrag>;
  readonly context: ScreenContext;
  readonly windows: WindowStores;
}): React.JSX.Element {
  const { frameStore } = context;
  const isWeb = context.bridge.source === "web";
  const isBehindList = useWindowStore(frameStore, isScreenBehindList);
  const isFrameFolded = useWindowStore(frameStore, (state) => state.isFrameFolded);
  const { views, focused } = useWindowStore(frameStore, (state) => state.layout);
  // Flex grow factors below one can leave space unused once other views
  // reach their floors. Scale them together without changing the kept shares.
  const shareUnit = views.reduce((unit, view) => Math.min(unit, view.width), 1);
  const announce = useAnnounce();
  const edgeDrag = usePaneEdgeDrag();
  const clock = useClock();
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>(undefined, {
    isEnabled: views.length > 1 || isFrameFolded,
  });
  const coarse = useContext(CoarsePointerContext);
  const move = (id: string, index: number): void => {
    const current = frameStore.getState().layout;
    const view = current.views.find((each) => each.id === id);
    if (!view || index < 0 || index >= current.views.length) return;
    frameStore.insertView(view, index);
    announce(
      `Moved session to position ${String(index + 1)} of ${String(current.views.length)}.`,
      "polite",
    );
  };
  const movesFor = (view: SessionView, index: number): readonly MoveChoice[] | undefined => {
    if (!coarse || isFrameFolded || !routeSessionId(view.route)) return undefined;
    const moves: MoveChoice[] = [];
    if (index > 0) moves.push({ label: "Move left", move: () => move(view.id, index - 1) });
    if (index + 1 < views.length)
      moves.push({ label: "Move right", move: () => move(view.id, index + 1) });
    if (isWeb) return moves;
    for (const [number, target] of windows.viewDestinations(frameStore).entries()) {
      const title = target.openWindow.window.document.title;
      moves.push({
        label: `Move to window ${String(number + 1)}${title ? " · " + title : ""}`,
        move: () => windows.moveToWindow(frameStore, view, target),
      });
    }
    return moves;
  };
  const reorder = useReorderDrag(
    "horizontal",
    views.map((view) => view.id),
    move,
    clock,
    {
      isHandleRequired: true,
      ...(!isWeb && {
        beyond: {
          ...drag.beyond,
          onDrop: (key, release) => {
            drag.beyond.onDrop(key, release);
            reorder.settle();
          },
        },
      }),
    },
  );
  return (
    <PaneEdgeDragContext value={edgeDrag}>
      <div
        ref={scroll}
        className="meridian-session-views"
        {...(!isWeb && !isFrameFolded && drag.events)}
      >
        {views.map((view, index) => (
          <View
            key={view.id}
            view={view}
            index={index}
            context={context}
            windows={windows}
            isFocused={!isBehindList && index === focused}
            neighbor={isFrameFolded ? undefined : views[index + 1]}
            shareUnit={shareUnit}
            moves={movesFor(view, index)}
            register={reorder.itemRef(view.id)}
            grip={drag.native ? drag.handle(view) : reorder.handleRef(view.id)}
          />
        ))}
      </div>
    </PaneEdgeDragContext>
  );
}

interface ViewProps {
  readonly context: ScreenContext;
  readonly windows: WindowStores;
  readonly view: SessionView;
  readonly index: number;
  readonly isFocused: boolean;
  readonly neighbor: SessionView | undefined;
  readonly shareUnit: number;
  readonly moves: readonly MoveChoice[] | undefined;
  readonly register: (node: HTMLElement | null) => void;
  readonly grip: (node: HTMLElement | null) => void;
}

function View({
  context,
  windows,
  view,
  index,
  isFocused,
  neighbor,
  shareUnit,
  moves,
  register,
  grip,
}: ViewProps): React.JSX.Element {
  const actions = useSessionViews();
  const isResizing = useContext(PaneEdgeDragContext)?.isResizing;
  const clock = useClock();
  const { frameStore } = context;
  const sessionId = routeSessionId(view.route);
  const sessionStore = useActiveSessionStore(
    context.sessionStoreRegistry,
    context.hasServiceAnswered ? sessionId : undefined,
  );
  const node = useRef<HTMLDivElement>(null);
  const preview = useRef<ViewSplit | undefined>(undefined);
  const dismissals = useSessionDismissals(node);
  useBrowserBack(
    "view",
    isFocused && actions.isCommandTarget
      ? () => dismissals.view.dismissals.first({ target: null })?.dismiss
      : undefined,
  );
  const attach = useCallback(
    (element: HTMLDivElement | null) => {
      node.current = element;
      register(element);
    },
    [register],
  );
  const [paneFloor, setFloor] = useState(0);
  const paneWindows =
    sessionId === undefined || context.bridge.source === "web"
      ? undefined
      : {
          registerDetach: (act: () => void) => windows.registerDetach(frameStore, act),
          detach: (address: BlockPaneAddress) => windows.showPane(sessionId, address, "detach"),
          raise: (address: BlockPaneAddress | undefined) => {
            if (address) return windows.showPane(sessionId, address, "raise");
            windows.savedPanes.opened(sessionId);
            return false;
          },
          isRestoring: (kind: BlockPaneKind) =>
            windows.savedPanes.has(paneWindowId(kind, sessionId)),
          detachedAddress: (kind: BlockPaneKind) =>
            windows
              .list()
              .find(({ openWindow }) => openWindow.windowId === paneWindowId(kind, sessionId))
              ?.store.getState().detachedPane,
        };
  useLayoutEffect(() => {
    const viewNode = node.current;
    const scroller = viewNode?.parentElement;
    if (!isFocused || !viewNode || !scroller) return;
    revealInRow(scroller, viewNode, "pane-reveal", isResizing ? "instant" : undefined);
    // A rail drag or a narrower window can push a focused neighbor out of sight
    // without changing focus. Follow the changing box without restarting a glide.
    let width = scroller.getBoundingClientRect().width;
    return observeElementResize(scroller, ([entry]) => {
      if (!entry || entry.contentRect.width === width) return;
      width = entry.contentRect.width;
      if (width > 0) revealInRow(scroller, viewNode, "pane-reveal", "instant");
    });
  }, [isFocused, index, paneFloor, neighbor?.id, isResizing]);
  const id = useId();
  const label = useId();
  const focus = (): void => frameStore.focusView(index);
  return (
    <div
      id={id}
      ref={attach}
      data-session-view={view.id}
      inert={actions.isFrameFolded && !isFocused}
      className="meridian-session-views__view"
      style={{
        flexGrow: `var(${LIVE_GROW_PROPERTY}, ${String(view.width / shareUnit)})`,
        display: actions.isFrameFolded && !isFocused ? "none" : undefined,
        minWidth: actions.isFrameFolded
          ? 0
          : `calc(var(--meridian-conversation-floor) + ${String(sessionId ? paneFloor : 0)}rem)`,
      }}
      tabIndex={-1}
      onPointerDownCapture={focus}
      onFocusCapture={focus}
      onKeyDownCapture={isFocused ? dismissals.onKeyDownCapture : undefined}
    >
      <span className="meridian-session-views__floor" aria-hidden="true" />
      <SessionViewsContext
        value={{
          ...actions,
          route: view.route,
          routeWriteCount: view.routeWriteCount ?? 0,
          isFocused,
          isCommandTarget: isFocused && actions.isCommandTarget,
          moves,
          setPaneFloor: setFloor,
          titleGrip: !actions.isFrameFolded && sessionId && !moves ? grip : () => undefined,
          closeView: () => windows.closeView(frameStore, view.id),
          ...(paneWindows ? { paneWindows } : {}),
        }}
      >
        {windows.drag?.floating &&
        windows.drag.source === frameStore &&
        windows.drag.view.id === view.id ? null : (
          <ErrorBoundary subjectKey={view.route} regionName="session" clock={clock}>
            <ViewDismissalsContext value={dismissals.view}>
              <AppRouter context={{ ...context, route: view.route, sessionStore }} />
            </ViewDismissalsContext>
          </ErrorBoundary>
        )}
      </SessionViewsContext>
      {neighbor ? (
        <>
          <span className="meridian-visually-hidden" id={label}>
            Session view {index + 1}
          </span>
          <PaneEdge
            key={neighbor.id}
            controls={id}
            labelledBy={label}
            growKey="ArrowRight"
            measureLimits={measureViews}
            onPreview={(width) => {
              if (width === undefined) {
                preview.current?.left.style.removeProperty(LIVE_GROW_PROPERTY);
                preview.current?.right.style.removeProperty(LIVE_GROW_PROPERTY);
                preview.current = undefined;
                return;
              }
              const split = splitViews(node.current, view, neighbor, width, preview.current);
              if (!split) return;
              preview.current = split;
              split.left.style.setProperty(LIVE_GROW_PROPERTY, String(split.leftShare / shareUnit));
              split.right.style.setProperty(
                LIVE_GROW_PROPERTY,
                String(split.rightShare / shareUnit),
              );
            }}
            onSet={(width) => {
              const split = splitViews(node.current, view, neighbor, width);
              if (split) frameStore.resizeViews(index, split.leftShare, split.rightShare);
            }}
          />
        </>
      ) : null}
    </div>
  );
}

const LIVE_GROW_PROPERTY = "--meridian-view-grow-live";

interface ViewSplit {
  readonly left: HTMLElement;
  readonly right: HTMLElement;
  readonly leftShare: number;
  readonly rightShare: number;
  readonly totalPx: number;
  readonly pixelsPerShare: number;
}

/**
 * A floor can only increase the pixels per share. At least one side of a movable
 * divider is flexible, so the smaller ratio is the rate every flexible view gets.
 * Reuse that rate to leave all other views at their drawn widths and saved shares.
 */
function splitViews(
  left: HTMLElement | null,
  view: SessionView,
  neighbor: SessionView,
  width: number | undefined,
  preview?: ViewSplit,
): ViewSplit | undefined {
  const right = left?.nextElementSibling;
  if (!left || !isHTMLElement(right) || right.dataset["sessionView"] !== neighbor.id)
    return undefined;
  const { leftPx, rightPx, minimumPx, maximumPx } = viewPair(left, right);
  if (leftPx <= 0 || rightPx <= 0) return undefined;
  if (width === undefined && view.width === neighbor.width) return undefined;
  const totalPx = leftPx + rightPx;
  // The preview clears before release. A simultaneous resize can change how
  // much room the original pair has, so clamp to the pair as it stands now.
  const target = Math.max(minimumPx, Math.min(width ?? totalPx / 2, maximumPx));
  if (width !== undefined && target === leftPx) return undefined;
  // Preserve the conversion across moves to avoid accumulating pixel rounding.
  const pixelsPerShare =
    preview?.totalPx === totalPx
      ? preview.pixelsPerShare
      : Math.min(
          leftPx / (preview?.leftShare ?? view.width),
          rightPx / (preview?.rightShare ?? neighbor.width),
        );
  // On reset the smaller half sets the equal shares. A wider floor still
  // claims the rest, leaving neighboring views where they were.
  const other = totalPx - target;
  const equal = Math.min(target, other);
  const leftShare = (width === undefined ? equal : target) / pixelsPerShare;
  const rightShare = (width === undefined ? equal : other) / pixelsPerShare;
  if (![leftShare, rightShare].every((share) => Number.isFinite(share) && share > 0))
    return undefined;
  return { left, right, leftShare, rightShare, totalPx, pixelsPerShare };
}

function viewPair(left: Element, right: Element, watch?: ElementResizeWatch) {
  watch?.observe(right);
  const floor = (element: Element): number => {
    const box = element.querySelector(":scope > .meridian-session-views__floor");
    if (!box) return 0;
    watch?.observe(box);
    return box.getBoundingClientRect().width;
  };
  const leftPx = left.getBoundingClientRect().width;
  const rightPx = right.getBoundingClientRect().width;
  return { leftPx, rightPx, minimumPx: floor(left), maximumPx: leftPx + rightPx - floor(right) };
}

const measureViews: PaneEdgeProps["measureLimits"] = (view, watch) => {
  const next = view.nextElementSibling;
  return next ? viewPair(view, next, watch) : { minimumPx: 0, maximumPx: 0 };
};
