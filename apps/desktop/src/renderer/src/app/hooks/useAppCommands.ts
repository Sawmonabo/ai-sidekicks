// The commands every window offers, registered once for the app. A chord or a palette row runs in
// the window a person is using, so each command acts on the window used last: the one holding
// focus whenever a key is pressed or a row picked. A command with no view of its own states its
// refusal in a toast in that window.

import { useEffect } from "react";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import type { LastSettingsPage } from "#renderer/store/last-settings-page.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { commandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { publishCommandRefusalSink } from "#renderer/registries/commands/refusal.js";
import { publishCommandWindow } from "#renderer/registries/commands/command-window.js";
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
    windowStoreUsedLast,
    documentUsedLast,
    keyboardMap,
    appearance,
    screenRegistry,
    lastSettingsPage,
  } = input;

  const bridgeCommands = useBridgeCommands();

  useEffect(() => {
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
      ...bridgeCommands,
    ];
    const withdrawCommands = commandContributionRegistry.contribute({
      owner: "app",
      commands: appCommands,
      keyBindings: [],
    });
    // Published for as long as the commands are registered.
    const withdrawRefusalSink = publishCommandRefusalSink(() => {
      const windowStore = windowStoreUsedLast();
      if (windowStore === undefined) {
        return undefined;
      }
      return (refusal) => {
        windowStore.showToast({
          title: refusal.detail,
          ink: "refused",
          leaving: { kind: "close" },
        });
      };
    });
    const withdrawCommandWindow = publishCommandWindow(documentUsedLast);
    return () => {
      withdrawCommandWindow();
      withdrawRefusalSink();
      withdrawCommands();
    };
  }, [
    bridgeCommands,
    windowStoreUsedLast,
    documentUsedLast,
    screenRegistry,
    appearance,
    lastSettingsPage,
  ]);

  // Not awaited: `hydrateFrom` turns a failed read into a read refusal, so a rejection is a
  // defect.
  useEffect(() => {
    void keybindingOverrides.hydrateFrom(keyboardMap);
  }, [keyboardMap]);
}
