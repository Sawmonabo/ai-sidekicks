// The commands every window offers, registered once for the app. A chord or a palette row runs in
// the window a person is using, so each command acts on the window used last: the one holding
// focus whenever a key is pressed or a row picked. A command with no view of its own states its
// refusal in a toast in that window.

import { useEffect } from "react";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { CLOSE_VIEW_KEY } from "#shared/chord.js";

import type { WindowStores } from "../window/stores.js";
import {
  PANE_LAYOUT_COMMAND_GROUP,
  SESSIONS_COMMAND_GROUP,
} from "#renderer/registries/commands/groups.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import type { LastSettingsPage } from "#renderer/store/last-settings-page.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { commandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { publishCommandRefusalSink } from "#renderer/registries/commands/refusal.js";
import { publishCommandWindow } from "#renderer/registries/commands/command-window.js";
import type { Keybinding } from "#renderer/registries/commands/keybinding.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import type { ScreenRegistry } from "#renderer/registries/screens/registry.js";
import {
  buildNavigationCommands,
  buildRailControlCommands,
} from "#renderer/layout/NavigationRail/commands.js";
import { useBridgeCommands } from "#renderer/features/settings/index.js";

/** What the app's commands act through. */
export interface AppCommandsInput {
  readonly windowStores: WindowStores;
  readonly allowsWindows?: boolean;
  /** The store of the window used last; `undefined` while no window is open. */
  readonly windowStoreUsedLast: () => WindowStore | undefined;
  /** The document of the window used last, where a feature's command finds its mounted target. */
  readonly documentUsedLast: () => Document | undefined;
  /**
   * This machine's keyboard map, for the keybinding overrides: a rebound chord is
   * installed whether or not anybody opens the Keyboard page.
   */
  readonly keyboardMap: PlatformBridge["keyboardMap"];
  readonly appearance: AppearanceClient;
  /** The screen registry the windows mount through, for the destinations' own warm-up. */
  readonly screenRegistry: ScreenRegistry;
  /** The settings page last open, which the Settings command opens again. */
  readonly lastSettingsPage: LastSettingsPage;
}

/** Register the app's commands and hydrate the keyboard map. */
export function useAppCommands(input: AppCommandsInput): void {
  const {
    allowsWindows,
    windowStores,
    windowStoreUsedLast,
    documentUsedLast,
    keyboardMap,
    appearance,
    screenRegistry,
    lastSettingsPage,
  } = input;

  const bridgeCommands = useBridgeCommands();

  useEffect(() => {
    const mac = HOST_KEYBOARD_CONVENTION.applicationModifier === "Meta";
    const appCommands: readonly CommandDefinition[] = [
      ...buildNavigationCommands(
        (route) => {
          windowStoreUsedLast()?.navigate(route);
        },
        screenRegistry,
        lastSettingsPage,
      ),
      ...buildRailControlCommands({
        toggleSessionsList: () => {
          windowStoreUsedLast()?.toggleSessionsTrackList("sessions");
        },
        toggleNewSessionPicker: () => {
          windowStoreUsedLast()?.toggleNewSessionPicker();
        },
        toggleNotificationsList: () => {
          windowStoreUsedLast()?.toggleSessionsTrackList("notifications");
        },
        chooseNextColorScheme: () => {
          appearance.chooseNextScheme();
        },
      }),
      {
        id: "window.new",
        title: "New window",
        description: "Opens a new window with the new-session picker.",
        group: SESSIONS_COMMAND_GROUP,
        run: () => windowStores.newWindow(),
      },
      {
        id: "window.close",
        title: "Close session view",
        takesChord: false,
        group: SESSIONS_COMMAND_GROUP,
        run: () => windowStores.closeCurrent(),
      },
      {
        id: "window.focusLeft",
        title: "Focus session on the left",
        description: "Moves the focus to the session on the left in this window.",
        group: SESSIONS_COMMAND_GROUP,
        when: WHEN_SESSION_ACTIVE,
        run: () => windowStores.stepFocus(-1),
      },
      {
        id: "window.focusRight",
        title: "Focus session on the right",
        description: "Moves the focus to the session on the right in this window.",
        group: SESSIONS_COMMAND_GROUP,
        when: WHEN_SESSION_ACTIVE,
        run: () => windowStores.stepFocus(1),
      },
      {
        id: "paneLayout.toggleWindow",
        title: "Open in new window",
        description:
          "Moves the focused pane into a window of its own, and returns it to the session " +
          "when pressed in that window.",
        group: PANE_LAYOUT_COMMAND_GROUP,
        when: WHEN_SESSION_ACTIVE,
        run: () => windowStores.togglePaneWindow(),
      },
      ...bridgeCommands,
    ];
    const allowed = (id: string): boolean =>
      allowsWindows !== false ||
      (id !== "window.new" && id !== "window.close" && id !== "paneLayout.toggleWindow");
    const withdrawCommands = commandContributionRegistry.contribute({
      owner: "app",
      commands: appCommands.filter((command) => allowed(command.id)),
      keyBindings: (
        [
          { chord: "$mod+Shift+n", commandId: "window.new", allowInTextInput: true },
          { chord: `$mod+${CLOSE_VIEW_KEY}`, commandId: "window.close", allowInTextInput: true },
          {
            chord: mac ? "$mod+Alt+ArrowLeft" : "$mod+Alt+Shift+Home",
            commandId: "window.focusLeft",
            when: WHEN_SESSION_ACTIVE,
            allowInTextInput: true,
          },
          {
            chord: mac ? "$mod+Alt+ArrowRight" : "$mod+Alt+Shift+End",
            commandId: "window.focusRight",
            when: WHEN_SESSION_ACTIVE,
            allowInTextInput: true,
          },
          {
            chord: "$mod+Shift+a",
            commandId: "paneLayout.toggleWindow",
            when: WHEN_SESSION_ACTIVE,
            allowInTextInput: true,
          },
        ] satisfies readonly Keybinding[]
      ).filter((key) => allowed(key.commandId)),
    });
    // Published for as long as the commands are registered.
    const withdrawRefusalSink = publishCommandRefusalSink(() => {
      // The detached pane can dispatch a command against its session in another window.
      const windowStore = windowStores.list()[0]?.store;
      if (windowStore === undefined) {
        return undefined;
      }
      const active = windowStore.lastOpenedSessionId;
      return ({ id, when, feedback }, folder) => {
        const sessionId =
          feedback?.sessionId ??
          (when === WHEN_SESSION_ACTIVE
            ? active
            : when === "canInitializeGit"
              ? folder?.sessionId
              : undefined);
        const key = `command:${id}`;
        // A second press can be a successful no-op while the command still owns its first call.
        // Only that call can clear a standing failure.
        const actions = windowStore.toasts.pendingActs(sessionId);
        const attempt = actions.claim(windowStore, key);
        return (refusal) => {
          // Independent calls can overlap too. Report every real refusal and keep an older
          // success from clearing a failure that occurred after it was requested.
          if (!windowStore.toasts.acceptsResult(sessionId, actions)) return;
          if (refusal) {
            actions.supersede(windowStore, key);
            const dismiss = windowStore.showFailure(refusal.detail, sessionId, key);
            if (dismiss && feedback?.holdFailure) {
              const stack = windowStore.toasts.readable;
              const notice = stack
                .getState()
                .find(
                  (item) =>
                    "owner" in item &&
                    item.owner === windowStore &&
                    item.key === key &&
                    item.sessionId === sessionId,
                );
              if (notice) {
                const release = feedback.holdFailure(dismiss);
                if (!stack.getState().includes(notice)) return release();
                const stop = stack.subscribe((items) => {
                  if (items.includes(notice)) return;
                  stop();
                  release();
                });
              }
            }
          } else if (attempt?.isCurrent) {
            attempt.release();
            windowStore.toasts.resolve(windowStore, sessionId, key);
          }
        };
      };
    });
    const withdrawCommandWindow = publishCommandWindow(documentUsedLast, (listener) =>
      windowStores.subscribe(listener),
    );
    return () => {
      withdrawCommandWindow();
      withdrawRefusalSink();
      withdrawCommands();
    };
  }, [
    bridgeCommands,
    allowsWindows,
    windowStores,
    windowStoreUsedLast,
    documentUsedLast,
    screenRegistry,
    appearance,
    lastSettingsPage,
  ]);

  const clock = useBridgeClock();
  useEffect(() => keybindingOverrides.attach(keyboardMap, clock), [keyboardMap, clock]);
}
