// What main takes from Linux.

import { execFile } from "node:child_process";
import { readFile } from "node:fs/promises";
import { release } from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import { app } from "electron";

import type { ColorScheme } from "#shared/color-scheme.js";
import { linuxClipboardHost } from "../bridge/native/clipboard/linux.js";
import { LinuxInstalledEditors } from "../bridge/native/editors/linux.js";
import { isMissingPath } from "../services/missing-path.js";
import { type MainOperatingSystem, WAKE_HELPER } from "./contract.js";
import { DAEMON_OPERATING_SYSTEMS } from "./detached.js";
import { pcMainOperatingSystem } from "./pc.js";
import { installedAppImage, linuxInstallRecovery } from "./update/linux.js";
import { frontmostWindow } from "./window-order/linux.js";

/** Linux: what it shares with Windows, and a rename that needs its folder flushed to reach disk. */
export const LINUX_MAIN_OPERATING_SYSTEM: MainOperatingSystem = {
  ...pcMainOperatingSystem((run) => new LinuxInstalledEditors(run), { reveal: "Show in Folder" }),
  platform: "linux",
  wakeHelper: WAKE_HELPER,
  daemon: DAEMON_OPERATING_SYSTEMS.linux,
  updateBlock,
  installRecovery: linuxInstallRecovery,
  readHostColorScheme,
  frontmostWindow,
  get usesNativeViewDrag() {
    return usesWayland();
  },
  flushesFolderAfterRename: true,
  clipboardHost: linuxClipboardHost,
  // Linux alone keeps a selection clipboard beside the system one.
  hasPrimarySelection: true,
  // Runs under Xvfb in the test tiers, where an inactive reveal draws.
  ...(__TEST_TIER_BUILD__ ? { unobtrusiveWindows: { reveal: "inactive" } } : {}),
};

async function updateBlock(): ReturnType<NonNullable<MainOperatingSystem["updateBlock"]>> {
  // Package managers verify their own repository. Never invoke a standalone package installer.
  try {
    const kind = (await readFile(path.join(process.resourcesPath, "package-type"), "utf8")).trim();
    if (kind === "deb")
      return { kind: "packageManager", command: "sudo apt update && sudo apt upgrade" };
    if (kind === "rpm") return { kind: "packageManager", command: "sudo dnf upgrade" };
    if (kind !== "AppImage") return { kind: "noUpdater" };
  } catch (error) {
    if (!isMissingPath(error)) throw error;
  }
  return (await installedAppImage()) ? undefined : { kind: "noUpdater" };
}

function usesWayland(): boolean {
  const platform = app.commandLine.getSwitchValue("ozone-platform");
  if (platform && platform !== "auto") return platform === "wayland";
  return process.env["XDG_SESSION_TYPE"] === "wayland" || Boolean(process.env["WAYLAND_DISPLAY"]);
}

// A distribution can also run a Linux desktop or a private X server. WSLg's socket may be
// linked or bind-mounted into the distribution, so compare the sockets themselves.
async function usesWindowsDisplay(): Promise<boolean> {
  if (!process.env["WSL_INTEROP"] || !/microsoft/i.test(release())) return false;
  const wayland = usesWayland();
  const { DISPLAY, WAYLAND_DISPLAY, XDG_RUNTIME_DIR } = process.env;
  if (wayland && WAYLAND_DISPLAY !== "wayland-0") return false;
  if (!wayland && DISPLAY !== ":0" && DISPLAY !== ":0.0") return false;
  const socket = wayland ? path.join(XDG_RUNTIME_DIR ?? "", "wayland-0") : "/tmp/.X11-unix/X0";
  if (!path.isAbsolute(socket)) return false;
  const hostSocket = wayland ? "/mnt/wslg/runtime-dir/wayland-0" : "/mnt/wslg/.X11-unix/X0";
  try {
    const [local, host] = await Promise.all([stat(socket), stat(hostSocket)]);
    return local.isSocket() && local.dev === host.dev && local.ino === host.ino;
  } catch (failure) {
    if (isMissingPath(failure)) return false;
    throw failure;
  }
}

async function readHostColorScheme(): Promise<ColorScheme | undefined> {
  if (!(await usesWindowsDisplay())) return undefined;
  const systemFolder = "/mnt/c/Windows/System32";
  const { stdout } = await promisify(execFile)(
    path.join(systemFolder, "reg.exe"),
    [
      "query",
      "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
      "/v",
      "AppsUseLightTheme",
    ],
    // One registry value. Keep a stalled interop call bounded and pass no shell environment.
    {
      cwd: systemFolder,
      env: {},
      timeout: 1_500,
      killSignal: "SIGKILL",
      maxBuffer: 4096,
      encoding: "utf8",
    },
  );
  const value = /^\s*AppsUseLightTheme\s+REG_DWORD\s+0x([01])\s*$/mu.exec(stdout);
  if (!value) throw new Error("Windows returned an unknown app color scheme.");
  return value[1] === "0" ? "dark" : "light";
}
