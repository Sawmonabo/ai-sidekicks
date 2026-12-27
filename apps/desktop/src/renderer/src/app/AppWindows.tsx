// Every window a person sees, drawn from the console document. The console document is never
// shown; it keeps what every window shares (the session stores, the UI-state store, the drafts, the
// appearance and the app's commands) and opens each window with `window.open`: the window used last
// first, on the address the launch named, then the rest from the kept window layout, each on the
// address it was kept on, and reopens the window main asks for when none is open
// (`useKeptWindowLayout`). A safe start opens that one window on the sessions list, reads no kept
// layout and leaves it as it was, and says so in a toast whose `Restore windows` reopens the kept
// windows and ends the safe start.

import { useCallback, useEffect, useMemo, useState } from "react";

import { BlockCopyRendererContext } from "#renderer/components/Markdown/block-copy-offer.js";
import {
  DiagramPictures,
  DiagramPicturesContext,
} from "#renderer/components/Markdown/diagram/pictures.js";
import { startDiagramWorker } from "#renderer/components/Markdown/diagram/worker/connection.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { PictureReads, PictureReadsContext } from "#renderer/services/artifacts/picture-reads.js";
import { pictureCacheByteCap } from "#renderer/lib/picture-cache-cap.js";
import { useMachineSettingsStore } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { providerSectionsFeedFor } from "#renderer/services/daemon/provider-sections.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { useUpdateReading } from "#renderer/store/update/hooks/useUpdateReading.js";
import { type OpenWindows } from "#renderer/services/window/open-windows.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { MAXIMUM_LIVE_DRAFT_COUNT } from "#renderer/store/persistence/caps.js";
import { DefinitionOrderContext, definitionOrder } from "#renderer/store/agents/definitions.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { DEFAULT_ROUTE } from "#renderer/routing/routes.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { ProviderSectionsFeed } from "#renderer/store/providers/sections.js";
import { useProviderSectionsState } from "#renderer/store/providers/hooks/useProviderSectionsState.js";
import { type SessionBaseStateReader } from "#renderer/store/session/open/entry.js";
import { entityProjectorRegistry } from "#renderer/registries/entity-projectors/registry.js";
import { paneRegistry } from "#renderer/registries/panes/registry.js";
import { screenRegistry } from "#renderer/registries/screens/registry.js";
import { renderBlockCopy } from "#renderer/features/transcript/index.js";
import type { DesktopSelection } from "./window/machines.js";
import { hasTemporaryInput, useMachineSwitch } from "./hooks/useMachineSwitch.js";
import { useAppCommands } from "./hooks/useAppCommands.js";
import { useAppearance } from "./hooks/useAppearance.js";
import { useScreenReaderMode } from "./hooks/useScreenReaderMode.js";
import { useDiagramFaceWarm } from "./hooks/useDiagramFaceWarm.js";
import { useKeptWindowLayout } from "./hooks/useKeptWindowLayout.js";
import { useLazyBodyIdleWarm } from "./hooks/useLazyBodyIdleWarm.js";
import { useMarkdownWorkerWake } from "./hooks/useMarkdownWorkerWake.js";
import { WindowFloor } from "#renderer/layout/AppShell/FrameChrome.js";
import { useSendWindowSizes } from "./hooks/useSendWindowSizes.js";
import { useSessionStoreRegistry } from "./hooks/useSessionStoreRegistry.js";
import { useLastSettingsPage } from "./hooks/useLastSettingsPage.js";
import { useUiStateStore } from "./hooks/useUiStateStore.js";
import { useWindowDiagnostics } from "./hooks/useWindowDiagnostics.js";
import { useWindowStores } from "./hooks/useWindowStores.js";
import { useSafeStartToast } from "./hooks/useSafeStartToast.js";
import { useSettingsFileToasts } from "./hooks/useSettingsFileToasts.js";
import { useProviderUpdateToasts } from "./hooks/useProviderUpdateToasts.js";
import { AppWindow, type AppStores } from "./AppWindow.js";

/** What the bootstrap hands the app once the bridge has resolved. */
export interface AppWindowsProps {
  readonly selection?: DesktopSelection;
  readonly bridge: PlatformBridge;
  /** The call that reads one session's base state, handed to the session registry. */
  readonly readSession: SessionBaseStateReader;
  /** The windows the console document opens. */
  readonly openWindows: OpenWindows;
}

/**
 * The app: what every window shares, and one `AppWindow` per open window.
 *
 * The draft store owns only its own memory, so state holds it for the app's life; the registry,
 * UI-state and frame stores own resources (subscriptions, a database connection), so hooks hold
 * them for teardown.
 */
export function AppWindows(props: AppWindowsProps): React.JSX.Element {
  const { bridge, openWindows } = props;
  const consoleDocument = document;
  const [appTitle] = useState(() => consoleDocument.title);
  useWindowDiagnostics(bridge, openWindows);

  // Opening the database connection returns at once, so first paint waits on no storage.
  const uiStateStore = useUiStateStore();
  const order = useMemo(() => definitionOrder(uiStateStore), [uiStateStore]);
  useEffect(() => {
    void order.hydrate();
    return () => order.dispose();
  }, [order]);
  const lastSettingsPage = useLastSettingsPage(uiStateStore);

  const [draftStore] = useState(
    () => new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT }),
  );

  // One for the app, so every window's diagrams share one cache and one worker.
  const [diagramPictures] = useState(
    () =>
      new DiagramPictures(
        pictureCacheByteCap(bridge.app.physicalMemoryBytes),
        startDiagramWorker,
        () => {
          bridge.app.freeUnusedMemory?.();
        },
      ),
  );
  const [pictureReads] = useState(
    () => new PictureReads((bytes) => diagramPictures.reservePicture(bytes)),
  );
  useDiagramFaceWarm(diagramPictures, openWindows);

  const sessionStoreRegistry = useSessionStoreRegistry(entityProjectorRegistry, props.readSession);
  // A staged update still belongs to the app while all of its windows are closed.
  const clock = useBridgeClock();
  const device = bridge.desktop?.local ?? bridge;
  const updateReading = useUpdateReading(device.update, clock);

  const appStores: AppStores = {
    updateReading,
    sessionStoreRegistry,
    uiStateStore,
    draftStore,
    lastSettingsPage,
  };

  // Main keeps the appearance; every window applies what main kept and asks main for a change.
  const appearance = useAppearance(bridge, openWindows);
  const { floorRef, ready: sizesReady } = useSendWindowSizes(bridge);

  // A window opened again comes forward through main, which keeps test windows unobtrusive.
  useEffect(
    () =>
      openWindows.bringForwardThrough((windowId) => {
        bridge.window.bringForward(windowId).catch((failure: unknown) => {
          recordRejectedRequest("app/AppWindows", "bring-forward-failed", failure);
        });
      }),
    [openWindows, bridge],
  );

  useLazyBodyIdleWarm(paneRegistry, screenRegistry);

  // Each window's frame store, kept here so the app's commands act on the window used last.
  const { windowStores, windows, hasServiceAnswered } = useWindowStores(openWindows, bridge);
  const { value: machineSettings } = useMachineSettingsStore(bridge, hasServiceAnswered);
  const { value: deviceSettings } = useMachineSettingsStore(device, hasServiceAnswered);
  useScreenReaderMode(deviceSettings, openWindows);
  // The provider list is read once the service answers, and the windows stay under their boot
  // cover until it settles, so no screen draws a provider's name before the list holds it. A list
  // that could not be read lifts the cover too: each screen naming a provider then says it failed.
  const providerFeed = useMemo<ProviderSectionsFeed>(
    () => (deliver) =>
      windowStores.followService(
        () => providerSectionsFeedFor(bridge)(deliver),
        () => deliver({ kind: "paused" }),
      ),
    [bridge, windowStores],
  );
  const providerSections = useProviderSectionsState(providerFeed);
  const hasAppAnswered = hasServiceAnswered && providerSections.state.status !== "reading";
  const windowStoreUsedLast = useCallback(
    () => windowStores.commandWindow()?.store,
    [windowStores],
  );
  useMarkdownWorkerWake(sessionStoreRegistry, windows, bridge.app.physicalMemoryBytes);
  const documentUsedLast = useCallback(
    (): Document | undefined => windowStores.commandWindow()?.openWindow.window.document,
    [windowStores],
  );

  useAppCommands({
    windowStores,
    windowStoreUsedLast,
    documentUsedLast,
    keyboardMap: bridge.keyboardMap,
    allowsWindows: !bridge.web,
    appearance,
    screenRegistry,
    lastSettingsPage,
  });

  const switchQuestion = useMachineSwitch(
    bridge,
    props.selection,
    openWindows,
    windowStores,
    draftStore,
    sessionStoreRegistry,
  );
  useEffect(() => {
    if (switchQuestion && !windows.some(({ store }) => switchQuestion.owner === store))
      switchQuestion.answer(false);
  }, [switchQuestion, windows]);
  const layout = useKeptWindowLayout({
    selection: props.selection,
    sizesReady,
    openWindows,
    bridge,
    uiStateStore,
    windowStores,
    consoleDocument,
  });
  useEffect(() => {
    if (!sizesReady) return undefined;
    let approval: { id: string; since: number; current: () => boolean } | undefined;
    return bridge.window.subscribeToWindowAction?.(async (action) => {
      try {
        if (action === "new") windowStores.newWindow();
        else if (action === "close") windowStores.closeCurrent();
        else if (typeof action === "object") {
          if ("closeWindow" in action) {
            windowStores.closeWindow(action.closeWindow);
          } else if ("prepareClose" in action) {
            approval = undefined;
            const since = pendingSaves.failures;
            const current = await windowStores.approveLeaving();
            if (!current || !current()) throw new Error("Closing was canceled.");
            approval = { id: action.prepareClose, current, since };
          } else {
            const held = approval;
            if (held?.id !== action.finishClose) throw new Error("The console changed.");
            approval = undefined;
            await pendingSaves.flush("flush", held.since);
            if (
              !held.current() ||
              (action.forUpdate && hasTemporaryInput(draftStore, sessionStoreRegistry))
            ) {
              windowStores
                .commandWindow()
                ?.store.showFailure("Unsaved changes · Check the open windows");
              throw new Error("The desktop has unsaved input.");
            }
          }
        } else {
          await pendingSaves.flush(action);
          if (import.meta.env.DEV && action === "flushForReload") {
            // A safe start skips the kept layout but still has the same editors and leave guards.
            if (
              windowStores.drag ||
              windowStores
                .list()
                .some(({ store }) => !store.leaveGuard.canLeaveNow(DEFAULT_ROUTE)) ||
              hasTemporaryInput(draftStore, sessionStoreRegistry)
            )
              throw new Error("The desktop has unsaved input.");
          }
        }
      } catch (failure) {
        recordRejectedRequest("app/AppWindows", "window-action-failed", failure);
        throw failure;
      }
    });
  }, [bridge, windowStores, draftStore, sessionStoreRegistry, sizesReady]);
  useSafeStartToast(windowStores.toasts, layout);
  useSettingsFileToasts(windowStores.toasts, machineSettings, appearance);
  useProviderUpdateToasts(
    bridge,
    hasAppAnswered,
    providerSections.state,
    windowStores,
    uiStateStore,
  );

  return (
    <DefinitionOrderContext.Provider value={order}>
      <WindowFloor ref={floorRef} />
      <ProviderSectionsContext.Provider value={providerSections}>
        <DiagramPicturesContext.Provider value={diagramPictures}>
          <PictureReadsContext value={pictureReads}>
            <BlockCopyRendererContext.Provider value={renderBlockCopy}>
              {windows.map(({ openWindow, store }) => (
                <AppWindow
                  key={openWindow.windowId}
                  openWindow={openWindow}
                  windows={windowStores}
                  frameStore={store}
                  switchQuestion={switchQuestion}
                  bridge={bridge}
                  appStores={appStores}
                  appearance={appearance}
                  appTitle={appTitle}
                  hasServiceAnswered={hasAppAnswered}
                />
              ))}
            </BlockCopyRendererContext.Provider>
          </PictureReadsContext>
        </DiagramPicturesContext.Provider>
      </ProviderSectionsContext.Provider>
    </DefinitionOrderContext.Provider>
  );
}
