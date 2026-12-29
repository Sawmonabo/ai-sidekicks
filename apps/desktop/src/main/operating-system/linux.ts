// What main takes from Linux.

import { execFile } from "node:child_process";
import { constants } from "node:fs";
import { access, readFile, stat } from "node:fs/promises";
import { release } from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import { app } from "electron";

import type { ColorScheme } from "#shared/color-scheme.js";
import { linuxClipboardHost } from "../bridge/native/clipboard/linux.js";
import { LinuxInstalledEditors } from "../bridge/native/editors/linux.js";
import { isMissingPath } from "../services/missing-path.js";
import { type MainOperatingSystem, type ReadInstallerUpdate, WAKE_HELPER } from "./contract.js";
import { DAEMON_OPERATING_SYSTEMS, startDetachedProgram } from "./detached.js";
import { pcMainOperatingSystem } from "./pc.js";
import { linuxInstallRecovery } from "./update/linux.js";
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
  openWebAddress,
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

async function updateBlock(
  readInstaller: ReadInstallerUpdate | undefined,
): ReturnType<NonNullable<MainOperatingSystem["updateBlock"]>> {
  // Package managers verify their own repository. Never invoke a standalone package installer.
  if (!readInstaller) return { kind: "noUpdater" };
  const installer = await readInstaller();
  if (installer === null) return undefined;
  return installer.command
    ? { kind: "packageManager", command: installer.command }
    : { kind: "noUpdater" };
}

function usesWayland(): boolean {
  const platform = app.commandLine.getSwitchValue("ozone-platform");
  if (platform && platform !== "auto") return platform === "wayland";
  return process.env["XDG_SESSION_TYPE"] === "wayland" || Boolean(process.env["WAYLAND_DISPLAY"]);
}

// A distribution can also run a Linux desktop or a private X server. WSLg's socket may be
// linked or bind-mounted into the distribution, so compare the sockets themselves.
async function usesWindowsDisplay(): Promise<boolean> {
  const interop = process.env["WSL_INTEROP"];
  if (!interop || !path.isAbsolute(interop) || !/microsoft/i.test(release())) return false;
  const wayland = usesWayland();
  const { DISPLAY, WAYLAND_DISPLAY, XDG_RUNTIME_DIR } = process.env;
  if (wayland && WAYLAND_DISPLAY !== "wayland-0") return false;
  if (!wayland && DISPLAY !== ":0" && DISPLAY !== ":0.0") return false;
  const socket = wayland ? path.join(XDG_RUNTIME_DIR ?? "", "wayland-0") : "/tmp/.X11-unix/X0";
  if (!path.isAbsolute(socket)) return false;
  const hostSocket = wayland ? "/mnt/wslg/runtime-dir/wayland-0" : "/mnt/wslg/.X11-unix/X0";
  try {
    const [local, host, bridge] = await Promise.all([
      stat(socket),
      stat(hostSocket),
      stat(interop),
      access(interop, constants.W_OK),
    ]);
    return (
      bridge.isSocket() && local.isSocket() && local.dev === host.dev && local.ino === host.ino
    );
  } catch (failure) {
    if (isMissingPath(failure)) return false;
    throw failure;
  }
}

const WINDOWS_SYSTEM_FOLDER = "/mnt/c/Windows/System32";
const WINDOWS_URL_HANDLER = "rundll32.exe";

// Use the host's binaries and working directory. Only the interop socket needs to be inherited.
function runWindowsProgram(program: string, args: readonly string[], timeout: number) {
  return promisify(execFile)(path.join(WINDOWS_SYSTEM_FOLDER, program), args, {
    cwd: WINDOWS_SYSTEM_FOLDER,
    env: { WSL_INTEROP: process.env["WSL_INTEROP"] },
    timeout,
    killSignal: "SIGKILL",
    maxBuffer: 4096,
    encoding: "utf8",
  });
}

async function readHostColorScheme(): Promise<ColorScheme | undefined> {
  if (!(await usesWindowsDisplay())) return undefined;
  const { stdout } = await runWindowsProgram(
    "reg.exe",
    [
      "query",
      "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
      "/v",
      "AppsUseLightTheme",
    ],
    1_500,
  );
  const value = /^\s*AppsUseLightTheme\s+REG_DWORD\s+0x([01])\s*$/mu.exec(stdout);
  if (!value) throw new Error("Windows returned an unknown app color scheme.");
  return value[1] === "0" ? "dark" : "light";
}

async function canOpenWindowsBrowser(): Promise<boolean> {
  try {
    if (!(await usesWindowsDisplay())) return false;
    const [interop] = await Promise.all([
      readFile("/proc/sys/fs/binfmt_misc/WSLInterop", "utf8"),
      access(path.join(WINDOWS_SYSTEM_FOLDER, WINDOWS_URL_HANDLER), constants.X_OK),
    ]);
    return interop.startsWith("enabled\n");
  } catch {
    // No program has started. A restricted distribution can still use a Linux browser.
    return false;
  }
}

async function openWebAddress(href: string): Promise<void> {
  if (await canOpenWindowsBrowser()) {
    // Interop flattens the arguments into one Windows command line.
    if (/[\s"\p{Cc}]/u.test(href)) throw new Error("Invalid browser address.");
    try {
      await runWindowsProgram(WINDOWS_URL_HANDLER, ["url.dll,FileProtocolHandler", href], 10_000);
      return;
    } catch (failure) {
      // Only a missing executable or working directory proves the address was never dispatched.
      if (!isMissingPath(failure)) throw failure;
    }
  }

  const exit = Promise.withResolvers<number | null>();
  try {
    await startDetachedProgram("xdg-open", [href], process.env, exit.resolve);
  } catch (failure) {
    if (!isMissingPath(failure)) throw failure;
    await promisify(execFile)("/usr/bin/gio", ["open", href], {
      timeout: 10_000,
      killSignal: "SIGKILL",
      maxBuffer: 4096,
    });
    return;
  }
  // xdg-open can stay alive until the browser closes. Catch prompt refusals without killing it.
  const deadline = setTimeout(() => exit.resolve(0), 2_000);
  try {
    if ((await exit.promise) !== 0) throw new Error("The browser launcher failed.");
  } finally {
    clearTimeout(deadline);
  }
}
