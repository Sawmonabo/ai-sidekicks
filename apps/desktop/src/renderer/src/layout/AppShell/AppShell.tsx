// The window's persistent chrome (rail, sessions track, banners, toasts, command palette)
// around the routed screen.
//
// The frame's background is inert while a modal overlay is up. This is where the flag is folded
// from its three producers: the boot cover, the palette's open state and the window store's
// `isModalDialogOpen`.

import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { BellReading } from "#renderer/store/attention/bell.js";
import { useId, useLayoutEffect, useMemo, useRef, useSyncExternalStore } from "react";

import { MachineFolderDialog } from "./MachineFolderDialog.js";
import { WindowToasts } from "./WindowToasts.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { isScreenBehindList, visibleSessionsTrackList } from "#renderer/store/window/store.js";
import { isViewRoute } from "#renderer/store/window/layout/views.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { railDestinationFor } from "#renderer/routing/readers.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import type { LastSettingsPage } from "#renderer/store/last-settings-page.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import {
  SessionList,
  SessionSearch,
  SessionTransferDialog,
} from "#renderer/features/sessions/index.js";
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
import { useSessionsTrackWidth } from "./hooks/useSessionsTrackWidth.js";
import { useRailChords } from "./hooks/useRailChords.js";

/** What the window hands `AppShell`: its store, screens, palette and chords, and the screen. */
export interface AppShellProps {
  readonly context: Pick<ScreenContext, "frameStore" | "bridge" | "uiStateStore">;
  readonly isActiveWindow: boolean;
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
  const { bridge, frameStore, uiStateStore } = context;
  const { reading } = useAttention();
  const { machines } = bridge;
  const bell = machines?.bell;
  const notices = useSyncExternalStore<BellReading>(
    bell?.subscribe ?? subscribeToNothing,
    bell?.snapshot ?? (() => reading),
  );
  const route = useWindowStore(frameStore, (state) => state.route);
  const banners = useWindowStore(frameStore, (state) => state.banners);
  // A boolean, so a window with no card up re-renders on nothing.
  const isModalDialogOpen = useWindowStore(frameStore, (state) => state.isModalDialogOpen);
  const sessionsTrackList = useWindowStore(frameStore, visibleSessionsTrackList);
  const isFrameFolded = useWindowStore(frameStore, (state) => state.isFrameFolded);
  const isBehindList = useWindowStore(frameStore, isScreenBehindList);
  const isSessionDetail = isFrameFolded && !isBehindList && isViewRoute(route);
  const isWindowFocused = useWindowStore(frameStore, (state) => state.isWindowFocused);
  const covered = props.isUnderBootCover || palette.open || isModalDialogOpen;
  const isForeground = props.isActiveWindow && isWindowFocused && !covered;
  useMarkAttentionSeen(bridge, frameStore, route, reading, isForeground && !isBehindList);
  const sessionsTrackWidth = useSessionsTrackWidth(uiStateStore);
  // The list follows its own selection. A committed width can rewrap headings
  // and shift row positions, while a screen-only change leaves them alone.
  const sessionList = useMemo(
    () => <SessionList bridge={bridge} frameStore={frameStore} uiStateStore={uiStateStore} />,
    [bridge, frameStore, uiStateStore, sessionsTrackWidth.widthPx],
  );
  const sessionsListId = useId();
  const notificationsListId = useId();
  const railChords = useRailChords(props.readBoundChord);

  const sessionsButton = useRef<HTMLButtonElement>(null);
  const notificationsButton = useRef<HTMLButtonElement>(null);
  const firstEntry = useRef<HTMLElement>(null);
  const pendingFocus = useRef<React.RefObject<HTMLElement | null> | undefined>(undefined);
  const notificationsOpening = useRef(0);
  const toggleNotifications = (): void => frameStore.toggleSessionsTrackList("notifications");
  const previousList = useRef<typeof sessionsTrackList>(undefined);
  const wasFolded = useRef(isFrameFolded);
  const previousRoute = useRef(route);
  useLayoutEffect(() => {
    const previous = previousList.current;
    const widened = wasFolded.current && !isFrameFolded;
    const moved = previousRoute.current !== route;
    wasFolded.current = isFrameFolded;
    previousList.current = sessionsTrackList;
    previousRoute.current = route;
    // A quick reopen can still find the closing list mounted in the sliding track.
    if (previous === "notifications" && sessionsTrackList !== "notifications") {
      notificationsOpening.current += 1;
    }

    // Widening restores the list beside a focused conversation. A destination
    // change gives focus to the new screen. Neither is a request to take focus.
    if (
      moved ||
      previous !== sessionsTrackList ||
      isSessionDetail ||
      palette.open ||
      !props.isActiveWindow ||
      !isWindowFocused
    )
      pendingFocus.current = undefined;
    if (sessionsTrackList === "notifications" && previous !== sessionsTrackList && !widened) {
      pendingFocus.current = firstEntry;
    } else if (
      !isSessionDetail &&
      !moved &&
      sessionsTrackList === undefined &&
      previous &&
      !frameStore.getState().isAskingToLeave
    ) {
      if (previous === "sessions") sessionsButton.current?.focus({ preventScroll: true });
      else pendingFocus.current = notificationsButton;
    }
    const pending = pendingFocus.current;
    if (covered || !pending) return;
    // Even without a transition Base UI can restore the popup opener in a
    // microtask on unmount. Follow it once for the still-current command.
    let current = true;
    queueMicrotask(() => {
      if (!current) return;
      pendingFocus.current = undefined;
      const state = frameStore.getState();
      if (
        state.route === route &&
        state.sessionsTrackList === sessionsTrackList &&
        !state.isModalDialogOpen &&
        isVisibleKeyTarget(pending.current)
      ) {
        pending.current?.focus({ preventScroll: true });
      }
    });
    return () => {
      current = false;
    };
  }, [
    route,
    sessionsTrackList,
    isSessionDetail,
    isFrameFolded,
    props.isActiveWindow,
    isWindowFocused,
    covered,
    palette.open,
    frameStore,
  ]);

  function openNotification(place: AppRoute, id?: MachineId): void {
    if (id && machines && machines.current !== id) {
      machines.openOn(id, place);
      return;
    }
    frameStore.navigate(place, {
      fromNotifications: true,
      afterCommit: (destination) => {
        queueMicrotask(() => {
          const state = destination.getState();
          if (state.route !== place || state.isModalDialogOpen) return;
          // Raising another window can leave its caret in a neighboring view.
          // A local list alongside a session keeps its own keyboard cursor.
          if (destination !== frameStore) {
            if (place.kind === "session") destination.focusSelectedView();
            return;
          }
          // A folded run replaces the list before its page has loaded.
          // Leave any focus the destination took alone.
          if (
            place.kind !== "workflows" ||
            !state.isFrameFolded ||
            state.sessionsTrackList !== undefined
          )
            return;
          const bell = notificationsButton.current;
          if (!bell || !isVisibleKeyTarget(bell)) return;
          const doc = bell.ownerDocument;
          if (doc.activeElement === doc.body || !isVisibleKeyTarget(doc.activeElement))
            bell.focus({ preventScroll: true });
        });
      },
    });
  }

  return (
    <AppFrame
      route={route}
      onFoldChange={(folded) => frameStore.setFrameFolded(folded)}
      isSessionDetail={isSessionDetail}
      isFrameFolded={isFrameFolded}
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
          announceChanges: isForeground,
          isExpanded: sessionsTrackList === "notifications",
          controlsId: notificationsListId,
          buttonRef: notificationsButton,
          ...(notices.phase === "read" ? { count: notices.summary.waiting.length } : {}),
          onToggle: toggleNotifications,
        },
        isUpdateStaged: props.isUpdateStaged,
      }}
      sessionsTrackWidth={sessionsTrackWidth}
      sessionsTrack={
        sessionsTrackList === "sessions" || isSessionDetail ? (
          <section id={sessionsListId} aria-label="Sessions">
            {props.isUnderBootCover ? null : sessionList}
          </section>
        ) : sessionsTrackList === "notifications" ? (
          <NotificationsList
            key={notificationsOpening.current}
            isForeground={isForeground}
            id={notificationsListId}
            firstEntryRef={firstEntry}
            onClose={toggleNotifications}
            reading={notices}
            onOpen={openNotification}
          />
        ) : undefined
      }
      modalOverlayOpen={covered}
      toasts={
        <WindowToasts
          frameStore={frameStore}
          isActiveWindow={props.isActiveWindow}
          isCovered={props.isUnderBootCover || palette.open}
        />
      }
      onWindowFloorChange={props.onWindowFloorChange}
      banners={banners}
      onDismissBanner={(bannerId) => {
        frameStore.dismissBanner(bannerId);
      }}
      overlays={
        <>
          <MachineFolderDialog />
          <SessionTransferDialog />
          <SessionSearch bridge={bridge} frameStore={frameStore} />
          <CommandPalette
            {...palette}
            frameStore={frameStore}
            registry={commandRegistry}
            convention={HOST_KEYBOARD_CONVENTION}
            scopeLabel={describePaletteScope(route)}
          />
        </>
      }
    >
      {props.children}
    </AppFrame>
  );
}

function subscribeToNothing(): () => void {
  return () => undefined;
}
