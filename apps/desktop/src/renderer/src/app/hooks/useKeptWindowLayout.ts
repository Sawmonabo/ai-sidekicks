// Opening the app's windows and keeping where they were. The window used last opens first, on the
// address the launch named, then the rest from the kept window layout, each on the address it was
// kept on; a launch that named no address brings the window used last back to its own kept address
// too, unless the person has already moved it. The kept layout then follows the open windows and
// every window's address, and only once its own read has settled, so a start never writes over
// the layout it is about to read. A window main asks for, when none a person sees is open, opens
// on the sessions list. A safe start opens that one window on the sessions list, reads no kept
// layout and leaves it as it was, until `Restore windows` reopens the kept windows and tells main
// the safe start ended.

import { useCallback, useEffect, useRef, useState } from "react";

import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { isViewRoute } from "#renderer/store/window/layout/views.js";
import { navigationRoute, railDestinationFor, routeSessionId } from "#renderer/routing/readers.js";
import { DEFAULT_ROUTE, formatRoute, parseRoute, type AppRoute } from "#renderer/routing/routes.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowRestore } from "#renderer/services/window/hooks/useWindowRestore.js";
import type { OpenWindows } from "#renderer/services/window/open-windows.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { WindowOpeningCause, WindowStore } from "#renderer/store/window/store.js";
import {
  keepWindows,
  readKeptWindows,
  type KeptWindow,
} from "#renderer/store/window/layout/kept.js";
import { SAFE_START_ATTRIBUTE } from "#shared/window/safe-start.js";
import { prepareWindowDocument } from "../window/document.js";
import type { DesktopSelection } from "../window/machines.js";
import type { WindowStores } from "../window/stores.js";

/** What the windows' opening offers the person: the safe start's way back to the kept windows. */
export interface KeptWindowLayout {
  /** A safe start or failed read holds the saved layout back until restored. */
  readonly isRestoreOffered: boolean;
  readonly isRestoring: boolean;
  /** Each unsuccessful request is new feedback, even in the same words. */
  readonly restoreFailures: number;
  /**
   * Reopen every kept window on its kept address and end the safe start; the kept layout follows
   * the windows after.
   */
  readonly restoreWindows: () => void;
}

/** What the windows are opened through and kept in. */
export interface KeptWindowLayoutOptions {
  readonly selection?: DesktopSelection | undefined;
  readonly sizesReady: boolean;
  readonly openWindows: OpenWindows;
  readonly bridge: PlatformBridge;
  readonly uiStateStore: UiStateStore;
  readonly windowStores: WindowStores;
  /** The console document, which carries the launch's address and the safe-start mark. */
  readonly consoleDocument: Document;
}

/** Open the app's windows once, keep their layout from then on, and close them all on unmount. */
export function useKeptWindowLayout(options: KeptWindowLayoutOptions): KeptWindowLayout {
  const {
    openWindows,
    bridge,
    selection,
    uiStateStore,
    windowStores,
    consoleDocument,
    sizesReady,
  } = options;
  // Read once: main marks the console document it serves, and the mark does not change.
  const [isSafeStart] = useState(() =>
    consoleDocument.documentElement.hasAttribute(SAFE_START_ATTRIBUTE),
  );
  const [launch] = useState(() =>
    isSafeStart || selection?.generation ? "" : consoleDocument.location.hash,
  );
  const [launchRoute] = useState(() => parseRoute(launch));
  const address = selection && launchRoute.kind === "session" ? launchRoute : undefined;
  const launchHash = address ? "" : launch;
  const pendingAddress = useRef(address);
  const restoredIds = useRef<Set<string> | undefined>(undefined);
  // A layout of detached panes alone still needs a console until one can actually open.
  const provisional = useRef<WindowStore | undefined>(undefined);
  // Whether the kept layout follows the windows: once its read settled, or once restored.
  const [keptFor, setLayoutKept] = useState<UiStateStore>();
  const isLayoutKept = keptFor === uiStateStore;
  const [restoreFailures, setRestoreFailures] = useState(0);
  const didRestoreFail = restoreFailures > 0;
  const [isRestoring, setRestoring] = useState(false);
  const clock = useBridgeClock();
  const restorations = useGenerationLatch();

  const applySaved = useCallback(
    async (isCurrent: () => boolean) => {
      // A failed acknowledgement can leave the restored windows in use.
      const restored = restoredIds.current;
      if (!restored) return;
      const kept = await readKeptWindows(uiStateStore);
      if (!isCurrent() || restoredIds.current !== restored) return;
      restoreLayout(
        openWindows,
        windowStores,
        kept,
        bridge.window.lastUsedWindowId,
        launchHash,
        restored,
      );
      provisional.current =
        !launchHash && kept.length > 0 && kept.every((item) => item.pane)
          ? windowStores
              .list()
              .find(({ openWindow }) => openWindow.windowId === bridge.window.lastUsedWindowId)
              ?.store
          : undefined;
      windowStores.savedPanes.hold(kept, restored);
      restoredIds.current = undefined;
    },
    [bridge, launchHash, openWindows, uiStateStore, windowStores],
  );

  // All native windows have stopped following their original stores when this cleanup runs.
  useEffect(() => () => selection?.release(openWindows), [openWindows, selection]);

  useEffect(() => {
    if (!sizesReady) return undefined;
    let isOpening = true;
    const retries = new ReadRetries(clock);
    const stopPreparing = openWindows.prepareEveryDocument(prepareWindowDocument);
    const windowUsedLast = bridge.window.lastUsedWindowId;
    function showPicker(): void {
      if (!bridge.machines?.startWithPicker) return;
      const store = windowStores.lastConsole()?.store;
      if (store && !store.getState().newSessionPicker) store.toggleNewSessionPicker();
    }
    if (bridge.web) {
      openWindows.open(windowUsedLast);
      showPicker();
      return () => {
        stopPreparing();
        openWindows.closeAll();
      };
    }
    if (selection?.generation) {
      if (!openWindows.list().length)
        openAt(openWindows, windowUsedLast, selection.route, "address");
      showPicker();
      if (!isSafeStart) setLayoutKept(uiStateStore);
      return stopPreparing;
    }
    const consoleLocation = consoleDocument.location;
    restoredIds.current = new Set();
    windowStores.savedPanes.begin();
    if (isSafeStart) {
      openAt(openWindows, windowUsedLast, DEFAULT_ROUTE);
    } else {
      openAt(openWindows, windowUsedLast, parseRoute(launchHash), "address");
    }
    if (!isSafeStart) {
      const openKeptWindows = async (): Promise<void> => {
        try {
          await applySaved(() => isOpening);
          if (isOpening) setLayoutKept(uiStateStore);
        } catch (failure) {
          if (!isOpening) return;
          recordRejectedRequest(KEPT_WINDOW_LAYOUT_SOURCE, "restore-windows-failed", failure);
          if (retries.noteFailed(() => void openKeptWindows()) === "spent") {
            setRestoreFailures((total) => total + 1);
          }
        }
      };
      void openKeptWindows();
    }
    // The launch's address went to the window used last; the console document routes nothing.
    consoleDocument.defaultView?.history.replaceState(
      null,
      "",
      `${consoleLocation.pathname}${consoleLocation.search}`,
    );
    return () => {
      isOpening = false;
      restoredIds.current = undefined;
      retries.cancel();
      stopPreparing();
      if (!selection) openWindows.closeAll();
    };
  }, [
    selection,
    openWindows,
    bridge,
    sizesReady,
    isSafeStart,
    applySaved,
    consoleDocument,
    clock,
    launchHash,
    uiStateStore,
    windowStores,
  ]);

  // Subscribe before releasing New windows, so a launch link reaches its own destination
  // before a picker becomes current. A fixture can finish its layout without taking a link.
  const layoutReady =
    sizesReady && (bridge.web !== undefined || isLayoutKept || isSafeStart || didRestoreFail);
  useEffect(() => {
    if (!layoutReady) return undefined;
    const navigate = (route: AppRoute): void => {
      const destination = windowStores.lastConsole();
      if (!destination) {
        openAt(openWindows, bridge.window.lastUsedWindowId, route, "address");
        return;
      }
      destination.store.navigate(route, {
        afterCommit: () => {
          const recipient = windowStores.destinationFor(route) ?? destination;
          // A redirected move already brought its recipient forward.
          if (recipient.store === destination.store)
            openWindows.open(recipient.openWindow.windowId);
        },
      });
    };
    const requestRoute = (route: AppRoute): void => {
      if (selection && route.kind === "session")
        selection.openAddress(route, () => navigate(route));
      else if (selection && bridge.remote) {
        if (selection.localId) selection.openOn(selection.localId, route);
        else windowStores.lastConsole()?.store.showFailure("Couldn’t find this computer.");
      } else navigate(route);
    };
    const requested = pendingAddress.current;
    pendingAddress.current = undefined;
    if (requested) requestRoute(requested);
    const unsubscribe = bridge.window.subscribeToNavigationRequest((request) => {
      const route = navigationRoute(request);
      if (!request.source) requestRoute(route);
      else if (selection && bridge.desktop?.directory.owns(request.source)) {
        if (selection.current === request.source.machineId) navigate(route);
        else selection.openOn(request.source.machineId, route);
      }
    });
    void bridge.window.markLayoutReady?.().catch((failure: unknown) => {
      recordRejectedRequest(KEPT_WINDOW_LAYOUT_SOURCE, "layout-ready-failed", failure);
    });
    return unsubscribe;
  }, [bridge, layoutReady, openWindows, windowStores, selection]);

  // The kept layout follows the open windows and their addresses, dropping a closed window only
  // while another stays open, so the last window closed comes back on the next start.
  useEffect(() => {
    if (!isLayoutKept) {
      if (import.meta.env.DEV && !isSafeStart) {
        return pendingSaves.register((action) =>
          action === "flushForReload"
            ? Promise.reject(new Error("The layout has not loaded."))
            : undefined,
        );
      }
      return undefined;
    }
    let queued = false;
    let stopped = false;
    let latest: ReturnType<typeof keepWindows> | undefined;
    let saved: typeof latest;
    const untouched = (store: WindowStore): boolean =>
      store === provisional.current &&
      !store.getState().routeWriteCount &&
      store.leaveGuard.canLeaveNow(DEFAULT_ROUTE);
    const write = (): void => {
      queued = false;
      if (stopped) return;
      const open = windowStores
        .list()
        .filter(({ openWindow }) => openWindow.windowId !== windowStores.drag?.floating);
      if (open.length > 0) {
        latest = keepWindows(
          uiStateStore,
          windowStores.savedPanes.includePending(
            open
              .filter(({ store }) => !windowStores.savedPanes.isPending || !untouched(store))
              .map(({ openWindow, store }) => {
                const { route, layout, detachedPane } = store.getState();
                return {
                  windowId: openWindow.windowId,
                  route,
                  ...(detachedPane ? { pane: detachedPane } : { layout }),
                };
              }),
          ),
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
    const stopWatching = windowStores.savedPanes.watch(
      bridge,
      uiStateStore,
      clock,
      ({ sessionId, address }, review) => {
        if (!windowStores.list().length) return false;
        try {
          if (!windowStores.showPane(sessionId, address, "restore", review)) return false;
        } catch (failure) {
          recordRejectedRequest(KEPT_WINDOW_LAYOUT_SOURCE, "restore-windows-failed", failure);
          return false;
        }
        const placeholder = windowStores.list().find(({ store }) => untouched(store));
        if (placeholder) {
          provisional.current = undefined;
          openWindows.close(placeholder.openWindow.windowId);
        }
        return true;
      },
    );
    // A refused write resolves normally. Reopening must use the layout still on screen.
    const release = import.meta.env.DEV
      ? pendingSaves.register(
          async (action) => {
            if (action !== "flushForReload") return;
            const pending = latest;
            if (
              !pending ||
              (await pending).outcome !== "written" ||
              !(await uiStateStore.health()).durable
            )
              throw new Error("The window layout was not saved.");
            saved = pending;
          },
          () => !stopped && !queued && latest === saved && saved !== undefined,
        )
      : undefined;
    return () => {
      stopped = true;
      release?.();
      stopWatching();
      unsubscribe();
    };
  }, [bridge, clock, isLayoutKept, isSafeStart, openWindows, uiStateStore, windowStores]);

  const reopenWindow = useCallback(
    (windowId: string) => {
      if (sizesReady) openAt(openWindows, windowId, DEFAULT_ROUTE);
    },
    [openWindows, sizesReady],
  );
  const endSafeStart = useWindowRestore(bridge.window, reopenWindow);

  const restoreWindows = useCallback(() => {
    if (isLayoutKept) return;
    const claim = restorations.claim(windowStores, "restore");
    if (!claim) return;
    setRestoring(true);
    const reopen = async (): Promise<void> => {
      try {
        await applySaved(() => claim.isCurrent);
        if (!claim.isCurrent) return;
        if (isSafeStart) await endSafeStart();
        claim.settle(() => setLayoutKept(uiStateStore));
      } catch (failure) {
        recordRejectedRequest(KEPT_WINDOW_LAYOUT_SOURCE, "restore-windows-failed", failure);
        claim.settle(() => setRestoreFailures((total) => total + 1));
      } finally {
        claim.settle(() => setRestoring(false));
        claim.release();
      }
    };
    void reopen();
  }, [
    applySaved,
    endSafeStart,
    windowStores,
    isLayoutKept,
    restorations,
    isSafeStart,
    uiStateStore,
  ]);

  return {
    isRestoreOffered: (isSafeStart || didRestoreFail) && !isLayoutKept,
    isRestoring,
    restoreFailures,
    restoreWindows,
  };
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
  restoredIds: Set<string>,
): void {
  const first = stores.list().find(({ openWindow }) => openWindow.windowId === lastId);
  const launch = parseRoute(launchHash);
  const changed =
    first &&
    (first.store.getState().routeWriteCount > 0 ||
      !first.store.leaveGuard.canLeaveNow(DEFAULT_ROUTE));
  const sessions = new Set<string>();
  const destinations = new Set<string>();
  const keptIds = new Set(kept.map((item) => item.windowId));
  const retained = keptIds.has(lastId);
  // Keep a partial restore's ids until it completes. A person may have edited a window since
  // the last attempt, or deliberately closed it.
  for (const { store, openWindow } of stores.list()) {
    if (openWindow.windowId === lastId && !changed && (retained || launchHash === "")) continue;
    if (keptIds.has(openWindow.windowId)) restoredIds.add(openWindow.windowId);
    const { route, layout, detachedPane } = store.getState();
    if (detachedPane) continue;
    for (const view of layout.views) {
      if (view.route.kind === "session") sessions.add(view.route.sessionId);
    }
    const destination = railDestinationFor(route);
    if (destination) destinations.add(destination);
  }
  // Leave the launch screen intact until every other destination is available. A link might
  // name a view in another saved window, so open that window last. If any earlier open fails
  // the launch stays available in exactly one place.
  let restoreFirst: (() => void) | undefined;
  let restoreLinked: (() => void) | undefined;
  const launchRail = railDestinationFor(launch);
  for (const item of kept) {
    if (restoredIds.has(item.windowId)) continue;
    if (item.pane) continue;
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
    const restore = (): void => {
      openAt(windows, item.windowId, route, "kept-layout");
      const restored = stores
        .list()
        .find(({ openWindow }) => openWindow.windowId === item.windowId);
      restored?.store.restoreViews({ views, focused }, route);
      restoredIds.add(item.windowId);
    };
    if (item.windowId === lastId) {
      restoreFirst = restore;
    } else if (
      (launch.kind === "session" &&
        views.some((view) => routeSessionId(view.route) === launch.sessionId)) ||
      (launchRail && launchRail !== "sessions" && railDestinationFor(route) === launchRail)
    ) {
      restoreLinked = restore;
    } else {
      restore();
    }
  }
  restoreLinked?.();
  restoreFirst?.();
  if (first && !changed) {
    if (launchHash !== "") {
      // A redirect brings its own recipient forward. A local address needs the same treatment
      // after the platform has revealed the other reopened windows.
      if (retained) first.store.replaceRoute(launch);
      const recipient = stores.destinationFor(launch);
      if (!recipient || recipient.store === first.store) windows.open(lastId);
    }
    if (!retained && launchHash === "" && kept.length > 0 && stores.list().length > 1) {
      windows.close(lastId);
    }
    const focus = kept[0]?.windowId;
    if (launchHash === "" && focus && windows.list().some((item) => item.windowId === focus)) {
      windows.open(focus);
    }
  }
}

// The subsystem a failed restore of the kept windows names in its diagnostic record.
const KEPT_WINDOW_LAYOUT_SOURCE = "app/hooks/useKeptWindowLayout";
