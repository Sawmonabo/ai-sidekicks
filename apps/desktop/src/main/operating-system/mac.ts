// What main takes from macOS.

import { systemPreferences } from "electron";
import { MacMachineClockReader } from "../bridge/machine-clock/mac.js";
import { macClipboardHost } from "../bridge/native/clipboard/mac.js";
import { MacInstalledEditors } from "../bridge/native/editors/mac.js";
import type { MainOperatingSystem } from "./contract.js";
import { DAEMON_OPERATING_SYSTEMS } from "./detached.js";

/**
 * macOS: the console fills the window under the traffic lights, an app keeps running with no
 * window, About sits in the application menu, and the region and clock are read from the person's
 * own settings.
 */
export const MAC_MAIN_OPERATING_SYSTEM: MainOperatingSystem = {
  platform: "darwin",
  daemon: DAEMON_OPERATING_SYSTEMS.darwin,
  // The daemon admits the packaged app by its code signature.
  isTokenPresented: (isPackaged) => !isPackaged,
  microphoneSettings: "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
  wakeHelper: {
    disclosure:
      "Turning this on asks once for an administrator password to install a small helper that only schedules wakes. Turning it off removes the helper.",
    turnedOff:
      "The wake helper is turned off in System Settings › General › Login Items & Extensions, so this Mac starts the window at the next wake.",
    missing: "The wake helper is missing. Turn this off and on to install it again.",
  },
  requestMicrophone: async () => {
    const status = systemPreferences.getMediaAccessStatus("microphone");
    return status === "not-determined"
      ? systemPreferences.askForMediaAccess("microphone")
      : status === "granted";
  },
  machineClock: new MacMachineClockReader(),
  installedEditors: (runProgram) => new MacInstalledEditors(runProgram),
  flushesFolderAfterRename: true,
  clipboardHost: macClipboardHost,
  hasPrimarySelection: false,
  // The overlay hands the document the traffic lights' area as `env(titlebar-area-*)`, which is
  // empty in fullscreen, so the rail's width and top inset follow the buttons.
  titleBar: { titleBarStyle: "hiddenInset", titleBarOverlay: true },
  keepsRunningWithNoWindow: true,
  applicationMenu: {
    fileMenuEnd: [],
    windowMenu: { role: "windowMenu" },
    // Chrome's console keys: Electron's own row sits on Preview's `Inspect`.
    developmentKeys: import.meta.env.DEV
      ? {
          reload: "Command+R",
          forceReload: "Command+Shift+R",
          toggleDeveloperTools: "Alt+Command+J",
        }
      : undefined,
    // The panel shows `version` in parentheses; unset, a development build would show Electron's.
    aboutPanelOptions: (version) => ({ version }),
    // Spelled out because Electron's own application menu adds Services.
    leadingMenus: [
      {
        role: "appMenu",
        submenu: [
          { role: "about" },
          { type: "separator" },
          { role: "hide" },
          { role: "hideOthers" },
          { role: "unhide" },
          { type: "separator" },
          { role: "quit" },
        ],
      },
    ],
    trailingMenus: () => [],
  },
  hasMenuBarIcon: true,
  // `show()` activates even an accessory app, so the window is never revealed; with throttling
  // off, Electron keeps drawing frames for a hidden window here (electron/electron#31016).
  ...(__TEST_TIER_BUILD__
    ? { unobtrusiveWindows: { reveal: "hidden", activationPolicy: "accessory" } }
    : {}),
};
