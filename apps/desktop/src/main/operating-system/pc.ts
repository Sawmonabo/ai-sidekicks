// What main takes alike from Windows and Linux: a title bar with native controls, an app that quits
// with its last window and keeps no menu-bar icon, the system locale's region and clock, About in a
// Help menu.

import { WINDOW_CAPTION_HEIGHT } from "#shared/window/size.js";
import {
  CLOSE_VIEW_KEY,
  PC_WINDOW_CLOSE_CHORD,
  encodeChordKeyCode,
  followsKeyPosition,
} from "#shared/chord.js";
import { SystemLocaleClockReader } from "../bridge/machine-clock/reader.js";
import { APP_ICON_FILE, resolveResourceFile } from "../services/resource-file.js";
import type { MainOperatingSystem } from "./contract.js";

/** What Windows and Linux supply main alike: all but the facts each system answers its own way. */
export type PcMainOperatingSystem = Omit<
  MainOperatingSystem,
  | "platform"
  | "installRecovery"
  | "daemon"
  | "flushesFolderAfterRename"
  | "clipboardHost"
  | "hasPrimarySelection"
  | "frontmostWindow"
  | "unobtrusiveWindows"
>;

/** The shared window and menu behavior, each system supplying its editor discovery. */
export function pcMainOperatingSystem(
  installedEditors: MainOperatingSystem["installedEditors"],
  words: Omit<MainOperatingSystem["hostWords"], "device">,
): PcMainOperatingSystem {
  return {
    hostWords: { device: "computer", ...words },
    isTokenPresented: () => true,
    machineClock: new SystemLocaleClockReader(),
    installedEditors,
    titleBar: {
      titleBarStyle: "hidden",
      titleBarOverlay: { height: WINDOW_CAPTION_HEIGHT },
      autoHideMenuBar: true,
    },
    keepsRunningWithNoWindow: false,
    // In the console Ctrl+W reaches either the view command or the focused shell. Keep the
    // menu accelerator available in other documents, including docked developer tools.
    configureDocumentShortcuts: (contents) => {
      contents.on("before-input-event", (_event, input) => {
        contents.setIgnoreMenuShortcuts(
          input.control &&
            !input.alt &&
            !input.meta &&
            !input.shift &&
            (followsKeyPosition(input.key)
              ? input.code === encodeChordKeyCode(CLOSE_VIEW_KEY)
              : input.key.toLowerCase() === CLOSE_VIEW_KEY),
        );
      });
    },
    applicationMenu: {
      fileMenuEnd: [{ type: "separator" }, { role: "quit" }],
      windowMenu: {
        role: "windowMenu",
        submenu: [
          { role: "minimize" },
          { role: "zoom" },
          { role: "close", accelerator: PC_WINDOW_CLOSE_CHORD },
        ],
      },
      // Leave Ctrl+R and function keys to the shell and Ctrl+Shift+I to the inspector.
      developmentKeys: import.meta.env.DEV
        ? {
            reload: "Control+Shift+R",
            forceReload: "Control+Shift+D",
            toggleDeveloperTools: "Control+Shift+J",
          }
        : undefined,
      aboutPanelOptions: (_version, location) => ({
        iconPath: resolveResourceFile(APP_ICON_FILE, location),
      }),
      leadingMenus: [],
      // The row names the app, since Electron's own reads a bare "About" on Linux.
      trailingMenus: (appName) => [
        { role: "help", submenu: [{ role: "about", label: `About ${appName}` }] },
      ],
    },
    hasMenuBarIcon: false,
  };
}
