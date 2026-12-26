// The `window` members as the preload carries them to main. A subscription keeps its handler
// here and hears every push main makes on its channel; the appearance's first delivery is main's
// current value, and a navigation request's the one main held, when it held one
// (`./navigation-requests.ts`).

import type { PaintedAppearance } from "#shared/appearance.js";
import {
  APPEARANCE_VALUE_CHANNEL,
  BRIDGE_CHANNELS,
  NAVIGATION_REQUEST_CHANNEL,
  REOPEN_WINDOW_CHANNEL,
  WINDOW_ACTION_CHANNEL,
  WindowActionSignal,
} from "#shared/bridge-channels.js";
import type { NavigationRequest, PreloadApi, WindowAction } from "#shared/preload-api.js";
import { MainPushes } from "./main-pushes.js";
import { NavigationRequests } from "./navigation-requests.js";
import type { PreloadIpc } from "./ipc.js";

/**
 * The `window` member the preload exposes to the console document, over `ipc`, which main
 * started with `lastUsedWindowId`.
 */
export function createWindowBridge(
  ipc: Pick<PreloadIpc, "invoke" | "on">,
  lastUsedWindowId: string,
): PreloadApi["window"] {
  let handle: ((action: WindowAction) => Promise<void>) | undefined;
  ipc.on(WINDOW_ACTION_CHANNEL, (event, action) => {
    const answer = (event as Electron.IpcRendererEvent).ports[0];
    const finished = (saved: boolean): void => {
      answer?.postMessage(saved);
      answer?.close();
    };
    if (!handle) {
      finished(false);
      return;
    }
    void handle(action as WindowAction).then(
      () => finished(true),
      () => finished(false),
    );
  });
  const appearance = new MainPushes<PaintedAppearance>();
  ipc.on(APPEARANCE_VALUE_CHANNEL, (_event, painted) => {
    appearance.deliver(painted as PaintedAppearance);
  });
  const reopenRequests = new MainPushes<string>();
  ipc.on(REOPEN_WINDOW_CHANNEL, (_event, windowId) => {
    reopenRequests.deliver(windowId as string);
  });
  const navigationRequests = new NavigationRequests(
    async () =>
      (await ipc.invoke(BRIDGE_CHANNELS.readNavigationRequest)) as NavigationRequest | null,
  );
  ipc.on(NAVIGATION_REQUEST_CHANNEL, (_event, request) => {
    navigationRequests.deliver(request as NavigationRequest);
  });
  return {
    lastUsedWindowId,
    setAppearance: async (choice, grounds): Promise<void> => {
      await ipc.invoke(BRIDGE_CHANNELS.setAppearance, { choice, grounds });
    },
    subscribeAppearance: (handler) =>
      appearance.subscribe(
        handler,
        async () => (await ipc.invoke(BRIDGE_CHANNELS.readAppearance)) as PaintedAppearance,
      ),
    setMinimumSize: async (windowId, size): Promise<void> => {
      await ipc.invoke(BRIDGE_CHANNELS.setMinimumSize, { windowId, size });
    },
    trackViewDrag: async (request) =>
      (await ipc.invoke(BRIDGE_CHANNELS.trackViewDrag, request)) as Awaited<
        ReturnType<PreloadApi["window"]["trackViewDrag"]>
      >,
    bringForward: async (windowId): Promise<void> => {
      await ipc.invoke(BRIDGE_CHANNELS.bringWindowForward, windowId);
    },
    showApplicationMenu: async (windowId): Promise<void> => {
      await ipc.invoke(BRIDGE_CHANNELS.showApplicationMenu, windowId);
    },
    paste: async (windowId): Promise<void> => {
      await ipc.invoke(BRIDGE_CHANNELS.pasteInWindow, windowId);
    },
    setDefaultSizes: async (sizes): Promise<void> => {
      await ipc.invoke(BRIDGE_CHANNELS.setDefaultSizes, sizes);
    },
    endSafeStart: async (): Promise<void> => {
      await ipc.invoke(BRIDGE_CHANNELS.endSafeStart);
    },
    subscribeToWindowAction: (handler) => {
      const subscription = (action: WindowAction): Promise<void> => handler(action);
      handle = subscription;
      void ipc.invoke(BRIDGE_CHANNELS.setWindowActionsReady, WindowActionSignal.Subscribed);
      return () => {
        if (handle !== subscription) return;
        handle = undefined;
        void ipc.invoke(BRIDGE_CHANNELS.setWindowActionsReady, WindowActionSignal.Unsubscribed);
      };
    },
    markLayoutReady: async () => {
      await ipc.invoke(BRIDGE_CHANNELS.setWindowActionsReady, WindowActionSignal.LayoutReady);
    },
    subscribeToReopenRequest: (handler) => reopenRequests.subscribe(handler),
    subscribeToNavigationRequest: (handler) => navigationRequests.subscribe(handler),
  };
}
