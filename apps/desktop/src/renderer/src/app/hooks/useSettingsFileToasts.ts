import { useEffect } from "react";

import type { SettingsFileRepair } from "@ai-sidekicks/contracts/machine/settings";
import type { AppToastSource, ToastQueue } from "#renderer/store/window/toasts.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import type { MachineSettingsStore } from "#renderer/services/machine-settings/store.js";

/** One reader for each file publishes its current repair across all open windows. */
export function useSettingsFileToasts(
  toasts: ToastQueue,
  machineSettings: MachineSettingsStore | undefined,
  appearance: AppearanceClient,
): void {
  useEffect(() => {
    const syncKeyboard = (): void => {
      const { canRetryRead, failedReadNumber, unreadKeyboardMapRead, usingDefaults, readFailure } =
        keybindingOverrides;
      syncRepair(toasts, KEYBOARD_MAP_WORDS, readFailure ? undefined : keybindingOverrides.repair);
      if (!canRetryRead) {
        toasts.withdraw("keyboard-read");
        return;
      }
      toasts.publish({
        source: "keyboard-read",
        revision: failedReadNumber,
        shownOnPage: (route) => route.kind === "settings" && route.page === "keyboard",
        title:
          unreadKeyboardMapRead === undefined
            ? "Couldn't read menu shortcuts"
            : KEYBOARD_MAP_WORDS.title,
        detail: usingDefaults ? "Using default shortcuts" : KEYBOARD_MAP_WORDS.kept,
        ink: "settled",
        leaving: { kind: "close" },
        act: RETRY_SHORTCUTS,
      });
    };
    const syncSettings = (): void => {
      const reading = machineSettings?.snapshot().reading;
      if (reading) syncRepair(toasts, MACHINE_SETTINGS_WORDS, reading.repair);
    };
    syncKeyboard();
    syncSettings();
    const stopKeyboardMap = keybindingOverrides.subscribe(syncKeyboard);
    const stopMachineSettings = machineSettings?.subscribe(syncSettings);
    const stopAppearance = appearance.subscribe((painted) => {
      syncRepair(toasts, APPEARANCE_WORDS, painted.repair);
    });
    return () => {
      stopKeyboardMap();
      stopMachineSettings?.();
      stopAppearance();
    };
  }, [machineSettings, appearance, toasts]);
}

interface SettingsFileWords {
  readonly file: AppToastSource;
  readonly title: string;
  readonly kept: string;
  readonly reset: string;
}

const RETRY_SHORTCUTS = {
  kind: "retry",
  onAct: () => void keybindingOverrides.retryRead(),
} as const;

const KEYBOARD_MAP_WORDS: SettingsFileWords = {
  file: "keyboard-map",
  title: "Couldn't read keyboard map",
  kept: "Shortcuts unchanged",
  reset: "Shortcuts reset to defaults",
};

const MACHINE_SETTINGS_WORDS: SettingsFileWords = {
  file: "machine-settings",
  title: "Couldn't read settings file",
  kept: "Settings restored with Remote Control, automatic account switching and automatic chat continuation off",
  reset: "Settings reset to defaults",
};

const APPEARANCE_WORDS: SettingsFileWords = {
  file: "appearance",
  title: "Couldn't read appearance file",
  kept: "Appearance unchanged",
  reset: "Appearance reset to defaults",
};

function syncRepair(
  toasts: ToastQueue,
  words: SettingsFileWords,
  repair: SettingsFileRepair | undefined,
): void {
  // A later save can stop reporting a completed repair. The person still gets to dismiss it.
  if (!repair) return;
  toasts.publish({
    source: words.file,
    revision: repair.repairedAt,
    title: words.title,
    detail: repair.restoredFrom === "lastGoodCopy" ? words.kept : words.reset,
    ink: "settled",
    leaving: { kind: "close" },
  });
}
