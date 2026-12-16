import { useEffect, useRef } from "react";

import type { SettingsFileRepair } from "@ai-sidekicks/contracts/machine/settings";
import type { ToastRequest } from "#renderer/store/window/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { PaintedAppearance } from "#shared/appearance.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { machineSettingsHolder } from "#renderer/services/machine-settings/holder.js";
import type { OpenWindowStore } from "../window/stores.js";

/** What a settings file's toast says, by file. */
interface SettingsFileWords {
  readonly file: string;
  readonly title: string;
  /** The line under the title when the last good copy was put back. */
  readonly unchanged: string;
  /** The line under the title when the defaults were put back. */
  readonly reset: string;
}

const KEYBOARD_MAP_WORDS: SettingsFileWords = {
  file: "keyboard-map",
  title: "Couldn't read keyboard map",
  unchanged: "Shortcuts unchanged",
  reset: "Shortcuts reset to defaults",
};

const MACHINE_SETTINGS_WORDS: SettingsFileWords = {
  file: "machine-settings",
  title: "Couldn't read settings file",
  unchanged: "Settings unchanged",
  reset: "Settings reset to defaults",
};

const APPEARANCE_WORDS: SettingsFileWords = {
  file: "appearance",
  title: "Couldn't read appearance file",
  unchanged: "Appearance unchanged",
  reset: "Appearance reset to defaults",
};

/**
 * Raises a toast in every open window for each settings file found broken and put back: the
 * keyboard map, the machine settings file and the appearance record. Each repair is keyed on its
 * file and its `repairedAt`, so a window shows it once and a later reading of it raises nothing; a
 * window opened later is shown the repairs still standing.
 */
export function useSettingsFileToasts(
  windows: readonly OpenWindowStore[],
  bridge: PlatformBridge,
  appearance: AppearanceClient,
): void {
  const windowsRef = useLatestRef(windows);
  const raiseStandingRef = useRef<(() => void) | undefined>(undefined);
  useEffect(() => {
    // Acquired here, so the window reads the settings feed from its start, not only while a
    // settings page that reads it is open.
    const machineSettings = machineSettingsHolder.acquire(bridge);
    machineSettings.start();
    let painted: PaintedAppearance | undefined;
    const raiseStanding = (): void => {
      const requests = standingRequests(
        machineSettings.snapshot().reading?.repair,
        painted?.repair,
      );
      for (const { store } of windowsRef.current) {
        for (const request of requests) {
          store.showToast(request);
        }
      }
    };
    raiseStandingRef.current = raiseStanding;
    raiseStanding();
    const stopKeyboardMap = keybindingOverrides.subscribe(raiseStanding);
    const stopMachineSettings = machineSettings.subscribe(raiseStanding);
    const stopAppearance = appearance.subscribe((next) => {
      painted = next;
      raiseStanding();
    });
    return () => {
      raiseStandingRef.current = undefined;
      stopKeyboardMap();
      stopMachineSettings();
      stopAppearance();
    };
  }, [bridge, appearance, windowsRef]);
  // A window opened since is shown what still stands; the keys keep the others from a repeat.
  useEffect(() => {
    raiseStandingRef.current?.();
  }, [windows]);
}

/** The toasts every window should have raised for what the three files' readings say now. */
function standingRequests(
  machineSettingsRepair: SettingsFileRepair | undefined,
  appearanceRepair: SettingsFileRepair | undefined,
): readonly ToastRequest[] {
  const requests: ToastRequest[] = [];
  const unreadRead = keybindingOverrides.unreadKeyboardMapRead;
  if (unreadRead !== undefined) {
    // No file was put back: the window runs on the shipped chords.
    requests.push({
      key: `${KEYBOARD_MAP_WORDS.file}:unread:${String(unreadRead)}`,
      title: KEYBOARD_MAP_WORDS.title,
      detail: KEYBOARD_MAP_WORDS.reset,
      ink: "settled",
      leaving: { kind: "close" },
    });
  }
  const keyboardMapRepair = keybindingOverrides.repair;
  if (keyboardMapRepair !== undefined) {
    requests.push(repairToast(KEYBOARD_MAP_WORDS, keyboardMapRepair));
  }
  if (machineSettingsRepair !== undefined) {
    requests.push(repairToast(MACHINE_SETTINGS_WORDS, machineSettingsRepair));
  }
  if (appearanceRepair !== undefined) {
    requests.push(repairToast(APPEARANCE_WORDS, appearanceRepair));
  }
  return requests;
}

function repairToast(words: SettingsFileWords, repair: SettingsFileRepair): ToastRequest {
  return {
    key: `${words.file}:${repair.repairedAt}`,
    title: words.title,
    detail: repair.restoredFrom === "lastGoodCopy" ? words.unchanged : words.reset,
    ink: "settled",
    leaving: { kind: "close" },
  };
}
