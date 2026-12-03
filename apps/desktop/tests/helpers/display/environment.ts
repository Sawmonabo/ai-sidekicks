// Display settings come from the Vitest coordinator, outside the environment a test inherits.

import { lstatSync, statSync } from "node:fs";
import process from "node:process";

/** The authenticated X11 display and its processes owned by this Vitest project. */
export interface PrivateX11Display {
  readonly kind: "x11";
  readonly address: string;
  readonly authority: string;
  readonly runtimeDirectory: string;
  readonly serverPid: number;
  readonly serverInode: number;
  readonly windowManagerPid?: number;
}

/** The isolation granted to a project by its global setup. */
export type ElectronTestDisplay = PrivateX11Display | { readonly kind: "native" };

declare module "vitest" {
  interface ProvidedContext {
    electronTestDisplay?: ElectronTestDisplay;
  }
}

const HOST_DISPLAY_VARIABLES = new Set([
  "DISPLAY",
  "XAUTHORITY",
  "XDG_RUNTIME_DIR",
  "XDG_SESSION_TYPE",
  "XDG_SESSION_DESKTOP",
  "XDG_CURRENT_DESKTOP",
  "XDG_ACTIVATION_TOKEN",
  "DESKTOP_STARTUP_ID",
  "DESKTOP_SESSION",
  "SESSION_MANAGER",
  "DBUS_SESSION_BUS_ADDRESS",
  "DBUS_SYSTEM_BUS_ADDRESS",
  "DBUS_STARTER_ADDRESS",
  "DBUS_STARTER_BUS_TYPE",
  "GDK_BACKEND",
  "QT_QPA_PLATFORM",
  "OZONE_PLATFORM",
  "ELECTRON_OZONE_PLATFORM_HINT",
  "MIR_SOCKET",
  "WSL_INTEROP",
]);

/** Removes inherited host display, audio and session bus settings. */
export function withoutHostDesktop(environment: NodeJS.ProcessEnv): Record<string, string> {
  const clean: Record<string, string> = {};
  for (const [name, value] of Object.entries(environment)) {
    if (
      value !== undefined &&
      !HOST_DISPLAY_VARIABLES.has(name) &&
      !/^(WAYLAND|PULSE|PIPEWIRE)_/u.test(name)
    ) {
      clean[name] = value;
    }
  }
  return clean;
}

/** Refuses an X11 address whose filesystem fallback could reach a separate display. */
export function assertNoX11SocketFallback(address: string): void {
  if (lstatSync(`/tmp/.X11-unix/X${address.slice(1)}`, { throwIfNoEntry: false }) !== undefined) {
    throw new Error(
      `X11 address ${address} has a filesystem socket that the project does not own.`,
    );
  }
}

/** Refuses a display that lost its original Xvfb server, authority or window manager. */
export function assertPrivateX11Display(display: PrivateX11Display): void {
  assertNoX11SocketFallback(display.address);
  if (statSync(`/proc/${String(display.serverPid)}`).ino !== display.serverInode) {
    throw new Error("The Xvfb process lost its original identity.");
  }
  if (display.windowManagerPid !== undefined) {
    process.kill(display.windowManagerPid, 0);
  }
  statSync(display.authority);
}

/** The common X11 configuration for the private display's window manager and Electron clients. */
export function privateX11Environment(
  environment: NodeJS.ProcessEnv,
  display: Pick<PrivateX11Display, "address" | "authority" | "runtimeDirectory">,
): Record<string, string> {
  return {
    ...withoutHostDesktop(environment),
    DISPLAY: display.address,
    XAUTHORITY: display.authority,
    XDG_RUNTIME_DIR: display.runtimeDirectory,
    XDG_SESSION_TYPE: "x11",
    GDK_BACKEND: "x11",
    DBUS_SESSION_BUS_ADDRESS: "disabled:",
    DBUS_SYSTEM_BUS_ADDRESS: "disabled:",
    PULSE_SERVER: `unix:${display.runtimeDirectory}/no-pulse`,
    NO_AT_BRIDGE: "1",
  };
}
