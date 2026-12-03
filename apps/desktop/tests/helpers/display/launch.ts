// Refuses to spawn Electron until this worker has a usable test display.

import process from "node:process";

import { inject } from "vitest";

import {
  assertPrivateX11Display,
  privateX11Environment,
  withoutHostDesktop,
} from "./environment.js";

/** Whether the dedicated native runner allows tests to show and activate app windows. */
export function mayShowNativeTestWindows(): boolean {
  return inject("electronTestDisplay")?.kind === "native";
}

/** The private service's environment and whether this launch needs a foreground window. */
export interface ElectronTestEnvironmentOptions {
  /** A service launched by the test harness in a private home and runtime directory. */
  readonly serviceEnvironment?: NodeJS.ProcessEnv;
  /** Whether the test must show and activate a native window. */
  readonly wantsShownWindow?: boolean | undefined;
}

/** The display environment for an Electron spawn. Refuses a missing or stopped private display. */
export function electronTestEnvironment(
  overrides: NodeJS.ProcessEnv = {},
  options: ElectronTestEnvironmentOptions = {},
): Record<string, string> {
  const display = inject("electronTestDisplay");
  if (display === undefined || (process.platform === "linux" && display.kind !== "x11")) {
    throw new Error(
      "Electron tests require a private test display. Run the desktop Vitest project with " +
        "its repository configuration.",
    );
  }
  const environment = { ...process.env, ...overrides, ...options.serviceEnvironment };
  if (display.kind === "native") {
    return withoutHostDesktop(environment);
  }
  if (options.wantsShownWindow === true) {
    throw new Error("A shown native Electron window requires the hosted macOS test job.");
  }
  try {
    assertPrivateX11Display(display);
  } catch (cause: unknown) {
    throw new Error(
      `The private Electron test display ${display.address} or its window manager stopped. ` +
        "Restart the Vitest run to create a fresh display.",
      { cause },
    );
  }
  return privateX11Environment(environment, {
    ...display,
    // The client and its isolated daemon locate the same socket in this private directory.
    runtimeDirectory: options.serviceEnvironment?.["XDG_RUNTIME_DIR"] ?? display.runtimeDirectory,
  });
}

/** Keeps Chromium on the configured X11 display, including under WSLg. */
export function electronTestDisplayArgs(platform: NodeJS.Platform = process.platform): string[] {
  return platform === "linux" ? ["--ozone-platform=x11"] : [];
}
