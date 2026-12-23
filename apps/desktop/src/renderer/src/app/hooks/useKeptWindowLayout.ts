// Opening the app's windows and keeping where they were. The window used last opens first, on the
// address the launch named, then the rest from the kept window layout, each on the address it was
// kept on; a launch that named no address brings the window used last back to its own kept address
// too, unless the person has already moved it. The kept layout then follows the open windows and
// every window's address, and only once its own read has settled, so a start never writes over
// the layout it is about to read. A window main asks for, when none a person sees is open, opens
// on the sessions list. A safe start opens that one window on the sessions list, reads no kept
// layout and leaves it as it was, until `Restore windows` reopens the kept windows and tells main
// the safe start ended.

import { useCallback, useEffect, useState } from "react";

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { isViewRoute } from "#renderer/store/window/layout/views.js";
import { navigationRoute, railDestinationFor, routeSessionId } from "#renderer/routing/readers.js";
import { DEFAULT_ROUTE, formatRoute, parseRoute, type AppRoute } from "#renderer/routing/routes.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWindowRestore } from "#renderer/services/window/hooks/useWindowRestore.js";
import type { OpenWindows } from "#renderer/services/window/open-windows.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type { WindowOpeningCause } from "#renderer/store/window/store.js";
import {
  keepWindows,
  readKeptWindows,
  type KeptWindow,
} from "#renderer/store/window/layout/kept.js";
import { isConsoleWindowId } from "#shared/window/frame-name.js";
import { SAFE_START_ATTRIBUTE } from "#shared/window/safe-start.js";
import { prepareWindowDocument } from "../window/document.js";
import type { WindowStores } from "../window/stores.js";

/** What the windows' opening offers the person: the safe start's way back to the kept windows. */
export interface KeptWindowLayout {
  /** Whether a safe start is holding the kept windows back, so its line shows. */
  readonly isRestoreOffered: boolean;
  /**
   * Reopen every kept window on its kept address and end the safe start; the kept layout follows
   * the windows after.
   */
  readonly restoreWindows: () => void;
}

/** What the windows are opened through and kept in. */
export interface KeptWindowLayoutOptions {
  readonly openWindows: OpenWindows;
  readonly bridge: PlatformBridge;
  readonly uiStateStore: UiStateStore;
  readonly windowStores: WindowStores;
  /** The console document, which carries the launch's address and the safe-start mark. */
  readonly consoleDocument: Document;
}

/** Open the app's windows once, keep their layout from then on, and close them all on unmount. */
export function useKeptWindowLayout(options: KeptWindowLayoutOptions): KeptWindowLayout {
  const { openWindows, bridge, uiStateStore, windowStores, consoleDocument } = options;
  // Read once: main marks the console document it serves, and the mark does not change.
  const [isSafeStart] = useState(() =>
    consoleDocument.documentElement.hasAttribute(SAFE_START_ATTRIBUTE),
  );
  // Whether the kept layout follows the windows: once its read settled, or once restored.
  const [isLayoutKept, setLayoutKept] = useState(false);
  const [didRestoreFail, setRestoreFailed] = useState(false);

  useEffect(() => {
    let isOpening = true;
    const stopPreparing = openWindows.prepareEveryDocument(prepareWindowDocument);
    const windowUsedLast = bridge.window.lastUsedWindowId;
    const consoleLocation = consoleDocument.location;
    const launchHash = consoleLocation.hash;
    if (isSafeStart) {
      openAt(openWindows, windowUsedLast, DEFAULT_ROUTE);
    } else {
      openAt(openWindows, windowUsedLast, parseRoute(launchHash), "address");
    }
    if (!isSafeStart) {
      void readKeptWindows(uiStateStore)
        .then((keptWindows) => {
          if (!isOpening) return;
          restoreLayout(openWindows, windowStores, keptWindows, windowUsedLast, launchHash);
          setLayoutKept(true);
        })
        .catch((failure: unknown) => {
          if (!isOpening) return;
          recordRejectedRequest(KEPT_WINDOW_LAYOUT_SOURCE, "restore-windows-failed", failure);
          windowStores.lastConsole()?.store.showToast({
            title: "Couldn't reopen windows",
            detail: "This view starts from its defaults",
            ink: "settled",
            leaving: { kind: "close" },
          });
          setRestoreFailed(true);
        });
    }
    // The launch's address went to the window used last; the console document routes nothing.
    consoleDocument.defaultView?.history.replaceState(
      null,
      "",
      `${consoleLocation.pathname}${consoleLocation.search}`,
    );
    return () => {
      isOpening = false;
      stopPreparing();
      openWindows.closeAll();
    };
  }, [openWindows, bridge, isSafeStart, uiStateStore, consoleDocument, windowStores]);

  // A link that launched the app waits for the kept windows, so a run already open comes
  // forward and a late restore cannot replace the address requested by the person.
  useEffect(() => {
    if (!isLayoutKept && !isSafeStart && !didRestoreFail) {
      return undefined;
    }
    return bridge.window.subscribeToNavigationRequest((request) => {
      const destination = windowStores.lastConsole();
      if (!destination) {
        openAt(openWindows, bridge.window.lastUsedWindowId, navigationRoute(request), "address");
        return;
      }
      destination.store.navigate(navigationRoute(request), {
        afterCommit: () => {
          const route = navigationRoute(request);
          const recipient = windowStores
            .list()
            .find(
              ({ store, openWindow }) =>
                isConsoleWindowId(openWindow.windowId) &&
                (route.kind === "session"
                  ? store.activeSessionId === route.sessionId
                  : store.getState().route.kind === route.kind),
            );
          if (recipient) openWindows.open(recipient.openWindow.windowId);
        },
      });
    });
  }, [bridge, isLayoutKept, isSafeStart, didRestoreFail, openWindows, windowStores]);

  // The kept layout follows the open windows and their addresses, dropping a closed window only
  // while another stays open, so the last window closed comes back on the next start.
  useEffect(() => {
    if (!isLayoutKept) {
      return undefined;
    }
    let queued = false;
    let stopped = false;
    const write = (): void => {
      queued = false;
      if (stopped) return;
      const open = windowStores
        .list()
        .filter(({ openWindow }) => openWindow.windowId !== windowStores.drag?.floating);
      if (open.length > 0) {
        void keepWindows(
          uiStateStore,
          open.map(({ openWindow, store }) => {
            const { route, layout, detachedPane } = store.getState();
            return {
              windowId: openWindow.windowId,
              route,
              ...(detachedPane ? { pane: detachedPane } : { layout }),
            };
          }),
        );
      }
    };
    // A move can open a window and close the old one in the same turn.
    const keep = (): void => {
      if (queued) return;
      queued = true;
      queueMicrotask(write);
    };
    keep();
    const unsubscribe = windowStores.subscribe(keep);
    return () => {
      stopped = true;
      unsubscribe();
    };
  }, [isLayoutKept, uiStateStore, windowStores]);

  const reopenWindow = useCallback(
    (windowId: string) => {
      openAt(openWindows, windowId, DEFAULT_ROUTE);
    },
    [openWindows],
  );
  const endSafeStart = useWindowRestore(bridge.window, reopenWindow);

  const restoreWindows = useCallback(() => {
    readKeptWindows(uiStateStore)
      .then((keptWindows) => {
        restoreLayout(openWindows, windowStores, keptWindows, bridge.window.lastUsedWindowId, "");
        return endSafeStart().then(() => setLayoutKept(true));
      })
      // A read that failed leaves `Restore windows` offered, so it can be pressed again; either
      // failure goes to the diagnostic capture.
      .catch((failure: unknown) => {
        recordRejectedRequest(KEPT_WINDOW_LAYOUT_SOURCE, "restore-windows-failed", failure);
      });
  }, [openWindows, uiStateStore, endSafeStart, windowStores, bridge]);

  return { isRestoreOffered: isSafeStart && !isLayoutKept, restoreWindows };
}

/**
 * Open `windowId` on `route`, which `cause` named, or with no cause on the start screen; nothing
 * for a window already open. The address is written before the window is announced, so the
 * window's store starts on it and knows what named it.
 */
function openAt(
  openWindows: OpenWindows,
  windowId: string,
  route: AppRoute,
  cause?: WindowOpeningCause,
): void {
  if (openWindows.list().some((openWindow) => openWindow.windowId === windowId)) {
    return;
  }
  openWindows.open(windowId, {
    hash: formatRoute(route),
    ...(cause === undefined ? {} : { cause }),
  });
}

/** Restore once per destination. An explicit launch address wins over the kept focus. */
function restoreLayout(
  windows: OpenWindows,
  stores: WindowStores,
  kept: readonly KeptWindow[],
  lastId: string,
  launchHash: string,
): void {
  const first = stores.list().find(({ openWindow }) => openWindow.windowId === lastId);
  const launch = parseRoute(launchHash);
  const changed = first && first.store.getState().routeWriteCount > 0;
  const sessions = new Set<string>();
  const destinations = new Set<string>();
  const retained = kept.some((item) => item.windowId === lastId);
  if (first && (changed || (!retained && launchHash !== ""))) {
    const { route, layout } = first.store.getState();
    for (const view of layout.views) {
      if (view.route.kind === "session") sessions.add(view.route.sessionId);
    }
    const destination = railDestinationFor(route);
    if (destination) destinations.add(destination);
  }
  for (const item of kept) {
    if (item.pane) {
      if (item.route.kind === "session") {
        stores.showPane(item.route.sessionId, item.pane, true, true);
      }
      continue;
    }
    if (item.windowId === lastId && (changed || !first)) continue;
    const selected = item.layout?.views[item.layout.focused];
    const views = (item.layout?.views ?? []).filter(({ route }) => {
      const sessionId = routeSessionId(route);
      if (!sessionId || sessions.has(sessionId)) return false;
      sessions.add(sessionId);
      return true;
    });
    const focused = selected ? Math.max(0, views.indexOf(selected)) : 0;
    let route = item.route;
    if (isViewRoute(route) || (route.kind === "sessions" && views.length > 0)) {
      route = views[focused]?.route ?? DEFAULT_ROUTE;
    }
    const rail = railDestinationFor(route);
    if (rail && rail !== "sessions") {
      if (destinations.has(rail)) route = views[focused]?.route ?? DEFAULT_ROUTE;
      destinations.add(rail);
    }
    openAt(windows, item.windowId, route, "kept-layout");
    const restored = stores.list().find(({ openWindow }) => openWindow.windowId === item.windowId);
    restored?.store.restoreViews({ views, focused }, route);
  }
  if (first && !changed) {
    if (!retained && launchHash === "" && kept.length > 0 && stores.list().length > 1) {
      windows.close(lastId);
    }
    const focus = kept[0]?.windowId;
    if (launchHash === "" && focus && windows.list().some((item) => item.windowId === focus)) {
      windows.open(focus);
    }
    if (launchHash !== "") first.store.replaceRoute(launch);
  }
}

// The subsystem a failed restore of the kept windows names in its diagnostic record.
const KEPT_WINDOW_LAYOUT_SOURCE = "app/hooks/useKeptWindowLayout";
