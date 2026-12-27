// What main takes from Windows.

import path from "node:path";

import { app as desktop, shell } from "electron";
import { APP_BUNDLE_IDENTIFIER, APP_DISPLAY_NAME } from "@ai-sidekicks/contracts/app-identity";
import { composeAppLink } from "@ai-sidekicks/contracts/app-link/uri";
import { taskbarOverlay } from "./taskbar.js";
import { windowsClipboardHost } from "../bridge/native/clipboard/windows.js";
import { WindowsInstalledEditors } from "../bridge/native/editors/windows.js";
import type { MainOperatingSystem } from "./contract.js";
import { DAEMON_OPERATING_SYSTEMS } from "./detached.js";
import { pcMainOperatingSystem } from "./pc.js";
import { windowsInstallRecovery } from "./update/windows.js";
import { frontmostWindow } from "./window-order/windows.js";

// The Start menu shortcut needs a stable toast activator for Action Center. The toast itself
// uses a protocol activation so Windows can reopen the app directly on a session or run.
const TOAST_ACTIVATOR_CLSID = "b66de55d-49b3-464c-8a69-d4169edf3b62";

/**
 * Windows: what it shares with Linux, and a rename that is on disk when it returns, so there is no
 * folder to flush.
 */
export const WINDOWS_MAIN_OPERATING_SYSTEM: MainOperatingSystem = {
  ...pcMainOperatingSystem((run) => new WindowsInstalledEditors(run), {
    reveal: "Show in File Explorer",
    wslSignIn: "Windows and the Linux app in WSL have separate sign-ins.",
  }),
  platform: "win32",
  installRecovery: windowsInstallRecovery,
  frontmostWindow,
  daemon: DAEMON_OPERATING_SYSTEMS.win32,
  configureWindowRendering: (window, contents) => {
    // A pin made from a development window needs the checkout argument to reopen this app.
    if (!desktop.isPackaged) {
      const executable = desktop.getPath("exe");
      window.setAppDetails({
        appId: APP_BUNDLE_IDENTIFIER,
        appIconPath: executable,
        relaunchCommand: `"${executable}" "${desktop.getAppPath()}"`,
        relaunchDisplayName: APP_DISPLAY_NAME,
      });
    }
    // Chromium can mark a focused window as occluded and stop delivering frames.
    // Minimizing a window on Windows does not always take focus away.
    const updateThrottling = (): void => {
      if (window.isDestroyed() || contents.isDestroyed()) return;
      const canThrottle = !window.isVisible() || window.isMinimized() || !window.isFocused();
      if (canThrottle !== contents.getBackgroundThrottling()) {
        contents.setBackgroundThrottling(canThrottle);
      }
    };
    window.on("focus", updateThrottling);
    window.on("blur", updateThrottling);
    window.on("minimize", updateThrottling);
    window.on("restore", updateThrottling);
    window.on("hide", updateThrottling);
    window.on("show", updateThrottling);
  },
  configureNotifications: (app) => app.setAppUserModelId(APP_BUNDLE_IDENTIFIER),
  registerNotificationShortcut: (app) => {
    const shortcut = path.join(
      app.getPath("appData"),
      "Microsoft",
      "Windows",
      "Start Menu",
      "Programs",
      `${APP_DISPLAY_NAME}.lnk`,
    );
    const details = shell.readShortcutLink(shortcut);
    if (path.relative(app.getPath("exe"), details.target) !== "") {
      throw new Error("The Start menu shortcut points to another install.");
    }
    if (
      details.appUserModelId === APP_BUNDLE_IDENTIFIER &&
      details.toastActivatorClsid?.toLowerCase() === TOAST_ACTIVATOR_CLSID
    ) {
      return;
    }
    if (
      !shell.writeShortcutLink(shortcut, "update", {
        target: details.target,
        appUserModelId: APP_BUNDLE_IDENTIFIER,
        toastActivatorClsid: TOAST_ACTIVATOR_CLSID,
      })
    ) {
      throw new Error("Windows could not register the notification shortcut.");
    }
  },
  taskbarOverlay,
  // Windows invokes the registered application for the URI even after the poster has exited.
  toastXml: (target, title, body) =>
    desktop.isPackaged
      ? `<toast activationType="protocol" launch="${composeAppLink(target)}">` +
        '<visual><binding template="ToastGeneric">' +
        `<text>${escapeText(title)}</text><text>${escapeText(body)}</text>` +
        '</binding></visual><audio silent="true"/></toast>'
      : undefined,
  microphoneSettings: "ms-settings:privacy-microphone",
  flushesFolderAfterRename: false,
  clipboardHost: windowsClipboardHost,
  hasPrimarySelection: false,
  // With throttling off, Electron still stops drawing frames for a hidden window here
  // (electron/electron#31016), so the window is shown without activating the app.
  ...(__TEST_TIER_BUILD__ ? { unobtrusiveWindows: { reveal: "inactive" } } : {}),
};

function escapeText(text: string): string {
  return text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}
