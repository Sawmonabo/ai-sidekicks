import { useEffect, useRef } from "react";

import type { SettingsFileRepair } from "@ai-sidekicks/contracts/machine/settings";
import type { ToastRequest, WindowStore } from "#renderer/store/window/store.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { PaintedAppearance } from "#shared/appearance.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import type { MachineSettingsStore } from "#renderer/services/machine-settings/store.js";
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
  machineSettings: MachineSettingsStore | undefined,
  appearance: AppearanceClient,
): void {
  const windowsRef = useLatestRef(windows);
  const raiseStandingRef = useRef<(() => void) | undefined>(undefined);
  useEffect(() => {
    let painted: PaintedAppearance | undefined;
    const raiseStanding = (): void => {
      const requests = standingRequests(
        machineSettings?.snapshot().reading?.repair,
        painted?.repair,
      );
      for (const { store } of windowsRef.current) {
        syncShortcutNotice(store);
        for (const request of requests) {
          store.showToast(request);
        }
      }
    };
    raiseStandingRef.current = raiseStanding;
    raiseStanding();
    const stopKeyboardMap = keybindingOverrides.subscribe(raiseStanding);
    const stopMachineSettings = machineSettings?.subscribe(raiseStanding);
    const stopAppearance = appearance.subscribe((next) => {
      painted = next;
      raiseStanding();
    });
    return () => {
      raiseStandingRef.current = undefined;
      stopKeyboardMap();
      stopMachineSettings?.();
      stopAppearance();
    };
  }, [machineSettings, appearance, windowsRef]);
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
  const keyboardMapRepair = keybindingOverrides.repair;
  if (keyboardMapRepair !== undefined && !keybindingOverrides.readFailure) {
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

const SHORTCUT_NOTICE_PREFIX = "keyboard-map:unread:";

/** Show a failed read only outside its own page, after the app's automatic tries are spent. */
function syncShortcutNotice(store: WindowStore): void {
  const { route, toasts } = store.getState();
  const { canRetryRead, failedReadNumber, unreadKeyboardMapRead, usingDefaults } =
    keybindingOverrides;
  const onKeyboard = route.kind === "settings" && route.page === "keyboard";
  const key =
    canRetryRead && !onKeyboard ? SHORTCUT_NOTICE_PREFIX + String(failedReadNumber) : undefined;
  for (const toast of toasts) {
    if (toast.key?.startsWith(SHORTCUT_NOTICE_PREFIX) && toast.key !== key) {
      store.takeToast(toast.id);
    }
  }
  if (!key) return;
  store.showToast({
    key,
    title:
      unreadKeyboardMapRead === undefined
        ? "Couldn't read menu shortcuts"
        : KEYBOARD_MAP_WORDS.title,
    detail: usingDefaults ? "Using default shortcuts" : KEYBOARD_MAP_WORDS.unchanged,
    ink: "settled",
    leaving: { kind: "close" },
  });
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
