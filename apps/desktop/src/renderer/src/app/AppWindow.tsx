// One window a person sees: its frame store, the bindings that keep it live, the `AppShell`
// around the routed screen, the alignment worker its diffs share and the window's one hover
// label, drawn into the window's own document through a portal from the console document's tree.
// Until the background service first answers the window draws its console's frame, inert, under
// its boot cover: the rail, the window frame and a session's pane arrangement at the sizes it was
// left at, with nothing that reads the service, so no session is opened and no chord is taken yet.
// At the answer the session opens and the screens fill in under the cover as it fades, the frame
// staying where it is.
// Everything below reads the window it is in from `OwnerWindowProvider`, and runs its frame work
// on that window's own paint through `WindowClockProvider`.

import { UnsentText } from "#renderer/components/UnsentText/UnsentText.js";
import { Dialog } from "@base-ui/react/dialog";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import type { SwitchQuestion } from "./hooks/useMachineSwitch.js";
import { useMemo } from "react";
import { createPortal, flushSync } from "react-dom";

import { WindowHoverLabel } from "#renderer/components/HoverLabel/WindowHoverLabel.js";
import { FolderPickerProvider } from "./FolderPickerProvider.js";
import { OwnerWindowProvider } from "#renderer/components/OwnerWindow/OwnerWindowProvider.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { useLocationHash } from "#renderer/routing/hooks/useLocationHash.js";
import { ModalClaimsContext } from "#renderer/hooks/useModalOverlayAirspace.js";
import { attentionFeedFor } from "#renderer/services/daemon/attention.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { WindowClockProvider } from "#renderer/services/platform/WindowClockProvider.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import type { OpenWindow } from "#renderer/services/window/open-windows.js";
import { AttentionProvider } from "#renderer/store/attention/AttentionProvider.js";
import { type DraftStore } from "#renderer/store/drafts.js";
import { type LastSettingsPage } from "#renderer/store/last-settings-page.js";
import { type UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { type SessionStoreRegistry } from "#renderer/store/session/registry.js";
import type { UpdateReadingBinding } from "#renderer/store/update/hooks/useUpdateReading.js";
import { isUpdateStaged } from "#renderer/store/update/reading.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { type WindowStore } from "#renderer/store/window/store.js";
import { paneRegistry } from "#renderer/registries/panes/registry.js";
import { type ScreenContext } from "#renderer/registries/screens/context.js";
import { screenRegistry } from "#renderer/registries/screens/registry.js";
import { AppShell } from "#renderer/layout/AppShell/AppShell.js";
import { WindowToasts } from "#renderer/layout/AppShell/WindowToasts.js";
import { WindowCaption } from "#renderer/layout/AppShell/WindowCaption.js";
import { BootCover } from "#renderer/layout/AppShell/BootCover.js";
import { useBootCover } from "#renderer/layout/AppShell/hooks/useBootCover.js";
import { OfflineRestore } from "#renderer/features/settings/index.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { CommandPalette } from "#renderer/layout/CommandPalette/CommandPalette.js";
import { describePaletteScope } from "#renderer/layout/CommandPalette/describe-scope.js";
import { isViewRoute } from "#renderer/store/window/layout/views.js";
import {
  type SessionViewActions,
  SessionViewsContext,
  useSessionViews,
} from "#renderer/store/window/hooks/useSessionViews.js";
import { SessionViews } from "./window/SessionViews.js";
import type { WindowStores } from "./window/stores.js";
import { DetachedPane, SessionDestinationsProvider } from "#renderer/features/sessions/index.js";
import { AlignmentWorkerProvider } from "#renderer/features/repos/index.js";
import { useActiveSessionStore } from "#renderer/store/session/hooks/useActiveSessionStore.js";
import { useGoneSessionReturn } from "./hooks/useGoneSessionReturn.js";
import { useHashRouteBinding } from "./hooks/useHashRouteBinding.js";
import { useHeldPaste } from "./hooks/useHeldPaste.js";
import { useWindowFocusRefresh } from "./hooks/useWindowFocusRefresh.js";
import { PreviewKeyContext } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { BoundChordContext } from "#renderer/components/ChordHint/ChordHint.js";
import { AccountCycle } from "#renderer/layout/AccountCycle/AccountCycle.js";
import { useAccountCycle } from "#renderer/layout/AccountCycle/hooks/useAccountCycle.js";
import { useWindowCommands } from "./hooks/useWindowCommands.js";
import { useViewDrag } from "./hooks/useViewDrag.js";
import { useWindowTitle } from "./hooks/useWindowTitle.js";
import { AppRouter } from "./AppRouter.js";
import { windowMountPoint } from "./window/document.js";

/** The stores every window shares, which the app keeps for as long as it runs. */
export interface AppStores {
  readonly updateReading: UpdateReadingBinding | undefined;
  readonly sessionStoreRegistry: SessionStoreRegistry;
  readonly uiStateStore: UiStateStore;
  readonly draftStore: DraftStore;
  readonly lastSettingsPage: LastSettingsPage;
}

/** What the app hands one window. */
export interface AppWindowProps {
  readonly switchQuestion?: SwitchQuestion | undefined;
  readonly openWindow: OpenWindow;
  readonly windows: WindowStores;
  /** This window's frame store, which the app keeps so its commands can act on it. */
  readonly frameStore: WindowStore;
  readonly bridge: PlatformBridge;
  readonly appStores: AppStores;
  readonly appearance: AppearanceClient;
  /** The app's own name, the title of a window whose route names nothing more particular. */
  readonly appTitle: string;
  /** Whether the current release has answered and the console may be shown. */
  readonly hasServiceAnswered: boolean;
}

/**
 * One window: its stores and bindings, its `AppShell` and its hover label, drawn in its own
 * document, under its boot cover until the service first answers.
 */
export function AppWindow(props: AppWindowProps): React.JSX.Element {
  const ownerWindow = props.openWindow.window;
  const body = (
    <OwnerWindowProvider window={ownerWindow}>
      <WindowClockProvider frames={ownerWindow}>
        <AlignmentWorkerProvider>
          <WindowBody {...props} />
        </AlignmentWorkerProvider>
        <WindowHoverLabel />
      </WindowClockProvider>
    </OwnerWindowProvider>
  );
  return props.bridge.web
    ? body
    : createPortal(body, windowMountPoint(ownerWindow.document), props.openWindow.windowId);
}

/** The window's title, its console, and its boot cover until the service has answered. */
function WindowBody(props: AppWindowProps): React.JSX.Element {
  const { frameStore, hasServiceAnswered } = props;
  const clock = useClock();
  const cover = useBootCover(frameStore, hasServiceAnswered);
  const remote = useWindowStore(frameStore, (state) => state.mainProcessState.remote);
  const update = props.appStores.updateReading?.reading;
  const recovery =
    !props.bridge.remote &&
    update?.kind === "state" &&
    (update.state.status === "error" || update.state.status === "restarting") &&
    update.state.recovering
      ? update.state.status
      : undefined;
  return (
    <div
      className="meridian-window"
      inert={props.switchQuestion !== undefined && props.switchQuestion.owner !== frameStore}
      data-caption={props.bridge.app.drawsWindowTitle}
    >
      <AttentionProvider
        canRead={hasServiceAnswered}
        attentionFeed={attentionFeedFor(props.bridge)}
        sessionDirectoryFeed={sessionDirectoryFeedFor(props.bridge)}
        clock={clock}
      >
        <ModalClaimsContext value={frameStore.modalDialogClaims}>
          <FolderPickerProvider bridge={props.bridge}>
            <WindowContents {...props} />
          </FolderPickerProvider>
          {props.switchQuestion?.owner === frameStore && (
            <DiscardOnSwitch question={props.switchQuestion} />
          )}
        </ModalClaimsContext>
      </AttentionProvider>
      {cover === undefined ? null : (
        <BootCover
          cover={cover}
          updateRecovery={recovery}
          requestStart={
            recovery === "error" && props.bridge.update
              ? props.bridge.update.requestRestart
              : props.bridge.daemon.requestStart
          }
          {...(props.bridge.remote
            ? { connection: { bridge: props.bridge, remote } }
            : {
                requestRestart: props.bridge.daemon.requestRestart,
                recovery: <OfflineRestore frameStore={frameStore} />,
              })}
        />
      )}
    </div>
  );
}

/** The active question covers only input that the original service has not saved. */
function DiscardOnSwitch({ question }: { readonly question: SwitchQuestion }): React.JSX.Element {
  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) question.answer(false);
      }}
    >
      <OverlayDialogPopup className="meridian-dialog" backdropClassName="meridian-dialog__backdrop">
        <Dialog.Title className="meridian-dialog__title">Discard unsaved edits?</Dialog.Title>
        <Dialog.Description className="meridian-dialog__description">
          Switching computers will discard unsaved edits in all windows. Saved drafts stay on their
          computer.
        </Dialog.Description>
        <UnsentText words={question.words} />
        <div className="meridian-dialog__actions">
          <Dialog.Close className="meridian-action-button">Stay</Dialog.Close>
          <button
            className="meridian-action-button meridian-action-button--raised"
            type="button"
            onClick={() => question.answer(true)}
          >
            Discard and switch
          </button>
        </div>
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}

/**
 * The window's bindings and chrome, its frame alone until the service has answered. The palette
 * follows the retained session, so session commands stay offered from Settings.
 */
function WindowContents(props: AppWindowProps): React.JSX.Element {
  const { frameStore, bridge, appStores, appearance, hasServiceAnswered } = props;
  const ownerWindow = props.openWindow.window;
  const { windows } = props;
  const actions = useSessionViews();
  const layout = useWindowStore(frameStore, (state) => state.layout);
  const isFrameFolded = useWindowStore(frameStore, (state) => state.isFrameFolded);
  const detachedPane = useWindowStore(frameStore, (state) => state.detachedPane);

  const route = useWindowStore(frameStore, (state) => state.route);
  const lastOpenedSessionId = useWindowStore(frameStore, (state) => state.lastOpenedSessionId);

  useGoneSessionReturn(frameStore, appStores.sessionStoreRegistry);

  // Focus triggers a refresh; nothing polls.
  useWindowFocusRefresh(frameStore, appStores.sessionStoreRegistry, ownerWindow);

  useHeldPaste(bridge, ownerWindow);

  const cycle = useAccountCycle(
    { bridge, frameStore, route, sessionStoreRegistry: appStores.sessionStoreRegistry },
    ownerWindow,
  );
  const { palette, previewContext, readBoundChord } = useWindowCommands({
    cycleAccounts: cycle.press,
    preparePalette: () => {
      if (!detachedPane) return;
      // Let the selected view publish its commands before the palette captures them.
      const select = windows.detachedSessionSelection();
      if (select) flushSync(select);
    },
    route,
    lastOpenedSessionId,
    ownerWindow,
    bridge,
    canTakeChords: hasServiceAnswered,
  });

  const clock = useClock();
  const { updateReading } = appStores;
  // The snapshot changes when any window's views move. A floating view can
  // also become visible when a drag ends without changing the window list.
  const windowList = windows.list();
  const isActiveWindow = windowList[0]?.store === frameStore;
  const viewActions = useMemo<SessionViewActions>(
    () => ({
      ...actions,
      isFrameFolded,
      isCommandTarget: detachedPane
        ? isActiveWindow
        : windows.commandWindow()?.store === frameStore,
      canCloseView: layout.views.length > 1,
      isOnScreen: (id) => windows.showing(id) !== undefined,
      canOpenInNewWindow: (id) =>
        !bridge.web && windows.showing(id)?.store.getState().layout.views.length !== 1,
      openBeside: (id, cursor, move) => windows.openBeside(frameStore, id, cursor, move),
      openInNewWindow: (id) => windows.openInNewWindow(id),
      closeView: () => windows.closeView(frameStore),
    }),
    [
      actions,
      isFrameFolded,
      detachedPane,
      isActiveWindow,
      windows,
      windowList,
      windows.drag?.floating,
      frameStore,
      layout.views.length,
      bridge.web,
    ],
  );

  // No session opens before the service has answered, since opening one reads it.
  const sessionStore = useActiveSessionStore(
    appStores.sessionStoreRegistry,
    hasServiceAnswered && (!isViewRoute(route) || detachedPane)
      ? frameStore.activeSessionId
      : undefined,
  );

  const screenContext: ScreenContext = {
    route,
    bridge,
    frameStore,
    sessionStore,
    sessionStoreRegistry: appStores.sessionStoreRegistry,
    hasServiceAnswered,
    paneRegistry,
    uiStateStore: appStores.uiStateStore,
    draftStore: appStores.draftStore,
    lastSettingsPage: appStores.lastSettingsPage,
    appearance,
    updateReading,
  };

  const drag = useViewDrag(windows, screenContext, ownerWindow);
  return (
    <SessionViewsContext value={viewActions}>
      {hasServiceAnswered ? <WindowTitle {...props} /> : null}
      <PreviewKeyContext value={previewContext}>
        <BoundChordContext value={readBoundChord}>
          <SessionDestinationsProvider context={screenContext}>
            {detachedPane ? (
              <LiveAnnouncerProvider clock={clock}>
                <DetachedPane
                  context={screenContext}
                  address={detachedPane}
                  windowId={props.openWindow.windowId}
                  onReturn={() =>
                    windows.returnPane({ store: frameStore, openWindow: props.openWindow })
                  }
                />
                <WindowToasts
                  frameStore={frameStore}
                  isActiveWindow={isActiveWindow}
                  isCovered={!hasServiceAnswered || palette.open}
                />
                <CommandPalette
                  {...palette}
                  frameStore={frameStore}
                  commandFrame={windows.commandWindow()?.store}
                  registry={commandRegistry}
                  convention={HOST_KEYBOARD_CONVENTION}
                  scopeLabel={describePaletteScope(route)}
                />
              </LiveAnnouncerProvider>
            ) : (
              <AppShell
                isActiveWindow={isActiveWindow}
                context={screenContext}
                screenRegistry={screenRegistry}
                lastSettingsPage={appStores.lastSettingsPage}
                palette={palette}
                readBoundChord={readBoundChord}
                isUpdateStaged={
                  updateReading !== undefined && isUpdateStaged(updateReading.reading)
                }
                isUnderBootCover={!hasServiceAnswered}
                onWindowFloorChange={(floor) => {
                  bridge.window
                    .setMinimumSize?.(props.openWindow.windowId, floor)
                    .catch((failure: unknown) => {
                      recordRejectedRequest("app/AppWindow", "minimum-size-not-set", failure);
                    });
                }}
              >
                {isViewRoute(route) ? (
                  <SessionViews context={screenContext} windows={windows} drag={drag} />
                ) : (
                  <AppRouter context={screenContext} />
                )}
              </AppShell>
            )}
          </SessionDestinationsProvider>
        </BoundChordContext>
      </PreviewKeyContext>
      {cycle.mark ? <AccountCycle {...cycle.mark} /> : null}
      <WindowAddress {...props} />
    </SessionViewsContext>
  );
}

/** A hash write echoes here. The shell follows only the route the window accepted. */
function WindowAddress({ frameStore, openWindow, bridge }: AppWindowProps): null {
  const ownerWindow = openWindow.window;
  const hash = useLocationHash(ownerWindow);
  useHashRouteBinding(frameStore, hash, ownerWindow, bridge.source === "web", bridge.machines);
  return null;
}

function WindowTitle({
  frameStore,
  openWindow,
  appTitle,
  bridge,
}: AppWindowProps): React.JSX.Element | null {
  const route = useWindowStore(frameStore, (state) => state.route);
  const pane = useWindowStore(frameStore, (state) => state.detachedPane?.kind);
  const title = useWindowTitle(openWindow.window, route, appTitle, bridge, pane);
  return bridge.app.drawsWindowTitle && bridge.window.showApplicationMenu ? (
    <WindowCaption appTitle={appTitle} title={title} windowId={openWindow.windowId} />
  ) : null;
}
