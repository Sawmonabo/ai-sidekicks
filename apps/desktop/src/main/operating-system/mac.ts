// What main takes from macOS.

import { constants } from "node:fs";
import { access } from "node:fs/promises";
import path from "node:path";
import { app, systemPreferences } from "electron";
import { runProgram } from "../bridge/native/editors/program-runner.js";
import { MacMachineClockReader } from "../bridge/machine-clock/mac.js";
import { macClipboardHost } from "../bridge/native/clipboard/mac.js";
import { MacInstalledEditors } from "../bridge/native/editors/mac.js";
import { type MainOperatingSystem, WAKE_HELPER } from "./contract.js";
import { DAEMON_OPERATING_SYSTEMS } from "./detached.js";
import { MacLoginAgent } from "./login-agent.js";
import { macInstallRecovery } from "./mac-update.js";
import { frontmostWindow } from "./window-order/mac.js";

/**
 * macOS: the console fills the window under the traffic lights, an app keeps running with no
 * window, About sits in the application menu, and the region and clock are read from the person's
 * own settings.
 */
export const MAC_MAIN_OPERATING_SYSTEM: MainOperatingSystem = {
  platform: "darwin",
  hostWords: { device: "Mac", reveal: "Show in Finder" },
  frontmostWindow,
  daemon: DAEMON_OPERATING_SYSTEMS.darwin,
  installRecovery: macInstallRecovery,
  updateBlock: async () => {
    if (!app.isInApplicationsFolder()) return { kind: "outsideApplications" };
    // ShipIt replaces the bundle by renaming it in its parent folder.
    try {
      await access(path.resolve(process.resourcesPath, "../../.."), constants.W_OK);
      return undefined;
    } catch {
      return { kind: "outsideApplications" };
    }
  },
  loginAgent: (helper, program, openForPerson, startSession) =>
    new MacLoginAgent(helper, program, openForPerson, startSession),
  openLoginItems: async () => {
    await runProgram("/usr/bin/osascript", [
      "-l",
      "JavaScript",
      "-e",
      'ObjC.import("ServiceManagement"); $.SMAppService.openSystemSettingsLoginItems;',
    ]);
  },
  // The daemon admits the packaged app by its code signature.
  isTokenPresented: (isPackaged) => !isPackaged,
  microphoneSettings: "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
  wakeHelper: {
    ...WAKE_HELPER,
    turnedOff:
      "The wake helper is turned off in System Settings › General › Login Items & Extensions, so this Mac starts the window at the next wake.",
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
