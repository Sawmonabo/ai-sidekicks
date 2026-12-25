import "./SessionViews.css";
import { useId, useCallback, useLayoutEffect, useRef, useState } from "react";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import type { BlockPaneAddress } from "#renderer/routing/panes/address.js";
import type { BlockPaneKind } from "#renderer/routing/panes/kinds.js";
import { PaneEdge } from "#renderer/components/PaneEdge/PaneEdge.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useReorderDrag } from "#renderer/hooks/useReorderDrag.js";
import { revealInRow } from "#renderer/lib/scroll/chokepoint.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { type ScreenContext } from "#renderer/registries/screens/context.js";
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
  const isBehindList = useWindowStore(frameStore, isScreenBehindList);
  const isFrameFolded = useWindowStore(frameStore, (state) => state.isFrameFolded);
  const { views, focused } = useWindowStore(frameStore, (state) => state.layout);
  const announce = useAnnounce();
  const clock = useClock();
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>(undefined, {
    isEnabled: views.length > 1 || isFrameFolded,
  });
  const reorder = useReorderDrag(
    "horizontal",
    views.map((view) => view.id),
    (id, index) => {
      const view = views.find((each) => each.id === id);
      if (!view) return;
      frameStore.insertView(view, index);
      announce(
        `Moved session to position ${String(index + 1)} of ${String(views.length)}.`,
        "polite",
      );
    },
    clock,
    {
      isHandleRequired: true,
      beyond: {
        ...drag.beyond,
        onDrop: (key) => {
          drag.beyond.onDrop(key);
          reorder.settle();
        },
      },
    },
  );
  return (
    <div ref={scroll} className="meridian-session-views" {...drag.events}>
      {views.map((view, index) => (
        <View
          key={view.id}
          view={view}
          index={index}
          context={context}
          windows={windows}
          isFocused={!isBehindList && index === focused}
          hasNeighbor={index < views.length - 1}
          register={reorder.itemRef(view.id)}
          grip={drag.native ? drag.handle(view) : reorder.handleRef(view.id)}
        />
      ))}
    </div>
  );
}

interface ViewProps {
  readonly context: ScreenContext;
  readonly windows: WindowStores;
  readonly view: SessionView;
  readonly index: number;
  readonly isFocused: boolean;
  readonly hasNeighbor: boolean;
  readonly register: (node: HTMLElement | null) => void;
  readonly grip: (node: HTMLElement | null) => void;
}

function View({
  context,
  windows,
  view,
  index,
  isFocused,
  hasNeighbor,
  register,
  grip,
}: ViewProps): React.JSX.Element {
  const actions = useSessionViews();
  const clock = useClock();
  const { frameStore } = context;
  const sessionId = routeSessionId(view.route);
  const sessionStore = useActiveSessionStore(
    context.sessionStoreRegistry,
    context.hasServiceAnswered ? sessionId : undefined,
  );
  const node = useRef<HTMLDivElement>(null);
  const dismissals = useSessionDismissals(node);
  const attach = useCallback(
    (element: HTMLDivElement | null) => {
      node.current = element;
      register(element);
    },
    [register],
  );
  const [paneFloor, setFloor] = useState(0);
  const paneWindows =
    sessionId === undefined
      ? undefined
      : {
          setFloor,
          registerDetach: (act: () => void) => windows.registerDetach(frameStore, act),
          detach: (address: BlockPaneAddress) => windows.showPane(sessionId, address, true),
          raise: (address: BlockPaneAddress) => windows.showPane(sessionId, address, false),
          isDetached: (kind: BlockPaneKind) =>
            windows
              .list()
              .some(({ openWindow }) => openWindow.windowId === paneWindowId(kind, sessionId)),
        };
  useLayoutEffect(() => {
    const viewNode = node.current;
    const scroller = viewNode?.parentElement;
    if (isFocused && viewNode && scroller) revealInRow(scroller, viewNode, "pane-reveal");
  }, [isFocused, index, paneFloor, hasNeighbor]);
  const id = useId();
  const label = useId();
  const focus = (): void => frameStore.focusView(index);
  return (
    <div
      id={id}
      ref={attach}
      data-session-view={view.id}
      className="meridian-session-views__view"
      style={{
        flexGrow: view.width,
        minWidth: `calc(var(--meridian-conversation-floor) + ${String(sessionId ? paneFloor : 0)}rem)`,
      }}
      tabIndex={-1}
      onPointerDownCapture={focus}
      onFocusCapture={focus}
      onKeyDownCapture={isFocused ? dismissals.onKeyDownCapture : undefined}
    >
      <SessionViewsContext
        value={{
          ...actions,
          route: view.route,
          routeWriteCount: view.routeWriteCount ?? 0,
          isFocused,
          isCommandTarget: isFocused && actions.isCommandTarget,
          titleGrip: sessionId ? grip : () => undefined,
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
      {hasNeighbor ? (
        <>
          <span className="meridian-visually-hidden" id={label}>
            Session view {index + 1}
          </span>
          <PaneEdge
            controls={id}
            labelledBy={label}
            growKey="ArrowRight"
            measure={() => measureViews(node.current)}
            onPreview={(width) => {
              const element = node.current;
              const neighbor = element?.nextElementSibling;
              if (!element || !neighbor) return;
              const next = neighbor as HTMLElement;
              const right = frameStore.getState().layout.views[index + 1];
              if (!right) return;
              const share = view.width + right.width;
              const total = element.offsetWidth + next.offsetWidth;
              const left = width === undefined ? view.width : (share * width) / total;
              element.style.flexGrow = String(left);
              next.style.flexGrow = String(share - left);
            }}
            onSet={(width) => {
              const element = node.current;
              const next = element?.nextElementSibling;
              if (element && next) {
                const total = element.offsetWidth + next.getBoundingClientRect().width;
                if (total > 0)
                  frameStore.resizeViews(index, width === undefined ? 0.5 : width / total);
              }
            }}
            onResizingChange={(resizing) => {
              node.current?.parentElement?.toggleAttribute("data-resizing", resizing);
            }}
          />
        </>
      ) : null}
    </div>
  );
}

function measureViews(view: HTMLElement | null) {
  const next = view?.nextElementSibling;
  const owner = view?.ownerDocument.defaultView;
  if (!view || !next || !owner) return { sizePx: 0, minimumPx: 0, maximumPx: 0 };
  const floor = (element: Element): number =>
    Number.parseFloat(owner.getComputedStyle(element).minWidth);
  return {
    sizePx: view.offsetWidth,
    minimumPx: floor(view),
    maximumPx: view.offsetWidth + next.getBoundingClientRect().width - floor(next),
  };
}
