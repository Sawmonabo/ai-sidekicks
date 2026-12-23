// The window's persistent chrome (rail, sessions track, banners, toasts, command palette)
// around the routed screen.
//
// The frame's background is inert while a modal overlay is up. This is where the flag is folded
// from its three producers: the boot cover, the palette's open state and the window store's
// `isModalDialogOpen`.

import { useId, useLayoutEffect, useRef } from "react";

import { Toast } from "#renderer/components/Toast/Toast.js";
import { ToastStack } from "#renderer/components/Toast/ToastStack.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { isScreenBehindList } from "#renderer/store/window/store.js";
import { isViewRoute } from "#renderer/store/window/layout/views.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { railDestinationFor } from "#renderer/routing/readers.js";
import type { LastSettingsPage } from "#renderer/store/last-settings-page.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { SessionList } from "#renderer/features/sessions/index.js";
import type { WindowSize } from "#shared/window/size.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import type { ScreenRegistry } from "#renderer/registries/screens/registry.js";
import { CommandPalette } from "../CommandPalette/CommandPalette.js";
import { describePaletteScope } from "../CommandPalette/describe-scope.js";
import type { CommandPaletteProps } from "../CommandPalette/hooks/useCommandPalette.js";
import {
  RAIL_ENTRIES,
  RAIL_SETTINGS_ENTRY,
  routeForDestination,
  warmDestination,
} from "../NavigationRail/destinations.js";
import { NotificationsList } from "../NotificationsList/NotificationsList.js";
import { AppFrame } from "./AppFrame.js";
import { useMarkAttentionSeen } from "./hooks/useMarkAttentionSeen.js";
import { useRailChords } from "./hooks/useRailChords.js";

/** What the window hands `AppShell`: its store, screens, palette and chords, and the screen. */
export interface AppShellProps {
  readonly context: Pick<ScreenContext, "frameStore" | "bridge">;
  /** The screen registry the window mounts through, for warming a destination on selection. */
  readonly screenRegistry: ScreenRegistry;
  /** The settings page last open, which the rail's Settings opens again. */
  readonly lastSettingsPage: LastSettingsPage;
  /**
   * The palette's window-owned props: its `when` context, bindings, open state and folder.
   */
  readonly palette: Pick<
    CommandPaletteProps,
    "context" | "bindings" | "folder" | "open" | "onOpenChange"
  >;
  /** The chord a command holds now, or `undefined` while it holds none. */
  readonly readBoundChord: (commandId: string) => string | undefined;
  /** Steps this window's color scheme to the next in its cycle. */
  readonly onCycleColorScheme: () => void;
  /** Whether an update is staged and waiting for the restart. */
  readonly isUpdateStaged: boolean;
  /** Whether the boot cover lies over the window, which leaves the frame under it inert. */
  readonly isUnderBootCover: boolean;
  /** The window's smallest size, in CSS px, reported on first layout and on every change. */
  readonly onWindowFloorChange: (floor: WindowSize) => void;
  /** The screen the route names. */
  readonly children: React.ReactNode;
}

/** The window's chrome around the routed screen. */
export function AppShell(props: AppShellProps): React.JSX.Element {
  const { context, screenRegistry, palette, lastSettingsPage } = props;
  const { frameStore } = context;
  const { reading } = useAttention();
  const route = useWindowStore(frameStore, (state) => state.route);
  const banners = useWindowStore(frameStore, (state) => state.banners);
  // A boolean, so a window with no card up re-renders on nothing.
  const isModalDialogOpen = useWindowStore(frameStore, (state) => state.isModalDialogOpen);
  const sessionsTrackList = useWindowStore(frameStore, (state) => state.sessionsTrackList);
  const isFrameFolded = useWindowStore(frameStore, (state) => state.isFrameFolded);
  const isBehindList = useWindowStore(frameStore, isScreenBehindList);
  const isSessionDetail = isFrameFolded && !isBehindList && isViewRoute(route);
  const toasts = useWindowStore(frameStore, (state) => state.toasts);
  const isWindowFocused = useWindowStore(frameStore, (state) => state.isWindowFocused);
  useMarkAttentionSeen(
    context.bridge,
    frameStore,
    route,
    reading,
    isWindowFocused &&
      !isBehindList &&
      !props.isUnderBootCover &&
      !palette.open &&
      !isModalDialogOpen,
  );
  const clock = useClock();
  const sessionsListId = useId();
  const notificationsListId = useId();
  const railChords = useRailChords(props.readBoundChord);

  const sessionsButton = useRef<HTMLButtonElement>(null);
  const notificationsButton = useRef<HTMLButtonElement>(null);
  const toggleNotifications = (): void => frameStore.toggleSessionsTrackList("notifications");
  const previousList = useRef(sessionsTrackList);
  const wasFolded = useRef(isFrameFolded);
  const previousRoute = useRef(route);
  useLayoutEffect(() => {
    // A destination change gives focus to the new screen. Only an explicit close returns it.
    if (
      !isSessionDetail &&
      route === previousRoute.current &&
      sessionsTrackList === undefined &&
      previousList.current !== undefined
    ) {
      const button = previousList.current === "sessions" ? sessionsButton : notificationsButton;
      button.current?.focus({ preventScroll: true });
    }
    wasFolded.current = isFrameFolded;
    previousList.current = sessionsTrackList;
    previousRoute.current = route;
  }, [route, sessionsTrackList, isSessionDetail, isFrameFolded]);

  return (
    <AppFrame
      route={route}
      onFoldChange={(folded) => frameStore.setFrameFolded(folded)}
      isSessionDetail={isSessionDetail}
      rail={{
        entries: RAIL_ENTRIES,
        settingsEntry: RAIL_SETTINGS_ENTRY,
        current: railDestinationFor(route),
        onSelect: (destination) => {
          // Warmed before navigating: `navigate` commits synchronously and the screen
          // mounts on the next commit, so the fetch is already in flight when it asks.
          warmDestination(screenRegistry, destination);
          frameStore.navigate(routeForDestination(destination, lastSettingsPage.pageId));
        },
        chords: railChords,
        sessionsList: {
          isExpanded: sessionsTrackList === "sessions",
          controlsId: sessionsListId,
          buttonRef: sessionsButton,
          onToggle: () => {
            frameStore.toggleSessionsTrackList("sessions");
          },
        },
        attention: {
          isExpanded: sessionsTrackList === "notifications",
          controlsId: notificationsListId,
          buttonRef: notificationsButton,
          ...(reading.phase === "read" ? { count: reading.summary.waiting.length } : {}),
          onToggle: toggleNotifications,
        },
        onCycleColorScheme: props.onCycleColorScheme,
        isUpdateStaged: props.isUpdateStaged,
      }}
      sessionsTrack={
        sessionsTrackList === "sessions" || isSessionDetail ? (
          <section id={sessionsListId} aria-label="Sessions">
            {props.isUnderBootCover ? null : <SessionList {...context} />}
          </section>
        ) : sessionsTrackList === "notifications" ? (
          <NotificationsList
            id={notificationsListId}
            focusOnMount={isFrameFolded || !wasFolded.current}
            onClose={toggleNotifications}
            reading={reading}
            onOpen={(route) => {
              frameStore.navigate(route);
            }}
          />
        ) : undefined
      }
      modalOverlayOpen={props.isUnderBootCover || palette.open || isModalDialogOpen}
      toasts={
        toasts.length === 0 ? undefined : (
          <ToastStack>
            {toasts.map((toast) => (
              <Toast
                key={toast.id}
                title={toast.title}
                detail={toast.detail}
                ink={toast.ink}
                leaving={toast.leaving}
                act={toast.act}
                isWindowFocused={isWindowFocused}
                clock={clock}
                onGone={() => {
                  frameStore.takeToast(toast.id);
                }}
              />
            ))}
          </ToastStack>
        )
      }
      onWindowFloorChange={props.onWindowFloorChange}
      banners={banners}
      onDismissBanner={(bannerId) => {
        frameStore.dismissBanner(bannerId);
      }}
      overlays={
        <CommandPalette
          {...palette}
          registry={commandRegistry}
          convention={HOST_KEYBOARD_CONVENTION}
          scopeLabel={describePaletteScope(route)}
        />
      }
    >
      {props.children}
    </AppFrame>
  );
}
